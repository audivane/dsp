//! Tunable cascades ([`FilterDesign::TunableCascade`]): one x2 stage per
//! doubling, input side first, each stage a fixed cascade recipe, a Kaiser
//! windowed sinc or an elliptic or inverse Chebyshev filter in
//! second-order sections. Admission gates, all off the real-time thread:
//!
//! 1. Fields and ratio ([`super::check`], [`super::rates`]): the bounds of
//!    every row, power-of-two ratios only, one row per doubling.
//! 2. Design ([`iir`], [`kaiser`]): f64 poles and zeros with the band edge
//!    prewarped, the bilinear transform, sections low Q first; refused
//!    when a coefficient or a pole is not finite or a rounded pole is on
//!    or outside the unit circle, or when the order, ripple and depth put
//!    the stopband past the stage's input Nyquist.
//! 3. Bands ([`scan_stage`], [`Designed`]): each stage's passband and
//!    stopband scanned (every pole's angle added to the grid, every peak
//!    near a limit refined); the whole cascade's response, the product of
//!    its stages at common frequencies, checked against its clocked
//!    impulse; its passband within [`MAX_RIPPLE_DB`] through the lowest
//!    pass edge and its images from the source Nyquist to the output
//!    Nyquist at least as deep as the weakest stage asks (a warning below
//!    [`FIXED_IMAGE_WARN_DB`] for a list with fixed rows).
//! 4. Safety ([`super::safety::check_impulse`]): every stage's impulse and
//!    the clocked impulse of the whole cascade through the gate (finite,
//!    nonzero, branch DC within 0.01 dB, boost at most 1 dB), the response
//!    quiet below [`QUIET_LEVEL`] of its peak within [`QUIET_FRAMES`]
//!    frames per unit of ratio, the residual past that bounded from the
//!    pole radii and included in the bounded-input peak.
//!
//! A refusal names its row: `design.stages[1].order` with "Stage 2 needs a
//! higher order or a lower passband end ...". A list whose every row is
//! the same fixed recipe is that cascade preset ([`legacy`]) and builds
//! with its runtime, bit for bit; the other lists are designed and checked
//! here and run on [`cascade::TunableRuntime`] (each stage's factor once,
//! the headroom once at the output). The gate's combined bounded-input
//! peak is reported ([`safety::Safety::l1_db`]); the limiter handles overs.

pub mod iir;

use super::{BuildContext, DesignError, FilterDesign, Plan, budget, kernel_cache, safety};
use crate::upsampling::presets::{FilterPreset, cascade};
use audivane_protocol::design::{
    CascadeStage, FieldError, TunableCascade, TunablePhase, TunableStage,
};
use realfft::RealFftPlanner;
use rustfft::num_complex::Complex64 as C;
use std::f64::consts::PI;
use std::sync::Arc;

/// The arithmetic of a designed stage (part of its cache key): f64
/// design, sections run in transposed direct form II with fused
/// multiply-adds ([`iir::Section::step`]).
pub const ARITHMETIC: &str = "f64 tdf2-fma v1";

/// Extra depth every adjustable stage is designed with, dB: unit DC
/// normalization lifts an even-order elliptic stopband by its ripple, and
/// the passband peaks of the other stages multiply into the images.
pub const STOP_MARGIN_DB: f64 = 1.0;

/// The longest Kaiser stage, taps.
pub const KAISER_MAX_TAPS: usize = 1023;

/// The passband end a fixed row is held to in the combined ripple check,
/// as a fraction of its input Nyquist.
pub const FIXED_PASS_EDGE: f64 = 0.8;

/// The largest passband deviation of the whole cascade through its lowest
/// pass edge, dB.
pub const MAX_RIPPLE_DB: f64 = 0.25;

/// Image depth under which a list with fixed rows is warned about, dB.
pub const FIXED_IMAGE_WARN_DB: f64 = 60.0;

/// A pinned passband end applies where it comes to this fraction of the
/// stage's input Nyquist; elsewhere the row's own fraction does.
pub const PIN_FRACTION: (f64, f64) = (0.02, 0.98);

/// Level (relative to the peak) under which the response counts as quiet:
/// 2^-60.
pub const QUIET_LEVEL: f64 = 8.673_617_379_884_035e-19;

/// Output frames per unit of ratio within which the response must be
/// quiet.
pub const QUIET_FRAMES: usize = 1 << 16;

/// A stage's own quiet level while the cascade is clocked: 2^-64 of its
/// peak (what it leaves out stays under [`QUIET_LEVEL`] at the output),
/// held for [`STAGE_QUIET_RUN`] samples once its input has ended.
const STAGE_QUIET_LEVEL: f64 = 5.421_010_862_427_522e-20;
const STAGE_QUIET_RUN: usize = 1 << 14;

/// Points of the scans per period of the first stage's output rate (each
/// later stage gets twice its predecessor's, so the frequency step is the
/// same at every stage).
const GRID_LOG2: u32 = 14;

/// Agreement of the stage product with the clocked impulse: absolute
/// (-180 dB, 0.1 dB at the deepest 140 dB stopband), and relative to the
/// larger of the two. The band checks take the worse of the two values on
/// the grid.
const AGREE_ABS: f64 = 1e-9;
const AGREE_REL: f64 = 1e-5;
/// The absolute agreement when a fixed direct-form table is in the list
/// (-160 dB): an order-30 table's recursion rounding on a long input is
/// about 1e-9 by itself.
const AGREE_ABS_DIRECT: f64 = 1e-8;

/// Most peaks refined per band.
const MAX_PEAKS: usize = 512;

fn stage_error(i: usize, field: &str, message: String) -> DesignError {
    let path = if field.is_empty() {
        format!("design.stages[{i}]")
    } else {
        format!("design.stages[{i}].{field}")
    };
    DesignError::Field(FieldError { path, message })
}

/// The cascade preset `t` is, when every row is the same fixed recipe.
pub fn legacy(t: &TunableCascade) -> Option<FilterDesign> {
    t.legacy().map(FilterDesign::Cascade)
}

/// `d` with a list of identical fixed rows replaced by its preset (what
/// builds it); other designs unchanged.
pub fn resolve(d: &FilterDesign) -> std::borrow::Cow<'_, FilterDesign> {
    match d {
        FilterDesign::TunableCascade(t) => match legacy(t) {
            Some(l) => std::borrow::Cow::Owned(l),
            None => std::borrow::Cow::Borrowed(d),
        },
        _ => std::borrow::Cow::Borrowed(d),
    }
}

/// The preset whose x2 stage a fixed row uses.
fn preset(stage: CascadeStage) -> FilterPreset {
    super::catalogue::runtime_preset(&FilterDesign::Cascade(stage))
        .expect("every cascade stage has a preset")
}

/// The passband end of `row` at a stage whose input runs at `rate`, as a
/// fraction of that Nyquist: a pinned frequency where it comes to
/// [`PIN_FRACTION`], else the row's fraction; [`FIXED_PASS_EDGE`] for a
/// fixed row. The second value is the pinned fraction when it did not fit.
pub fn pass_edge(row: &TunableStage, rate: f64) -> (f64, Option<f64>) {
    let (fraction, pin) = match *row {
        TunableStage::Fixed { .. } => return (FIXED_PASS_EDGE, None),
        TunableStage::Kaiser {
            passband_end,
            passband_end_hz,
            ..
        }
        | TunableStage::Elliptic {
            passband_end,
            passband_end_hz,
            ..
        }
        | TunableStage::InverseChebyshev {
            passband_end,
            passband_end_hz,
            ..
        } => (passband_end, passband_end_hz),
    };
    match pin {
        Some(hz) => {
            let f = hz / (rate / 2.0);
            if (PIN_FRACTION.0..=PIN_FRACTION.1).contains(&f) {
                (f, None)
            } else {
                (fraction, Some(f))
            }
        }
        None => (fraction, None),
    }
}

/// Notes for the design check: each pinned passband end that does not fit
/// its stage from `source_rate`.
pub fn notes(t: &TunableCascade, source_rate: u32) -> Vec<String> {
    let mut out = Vec::new();
    for (i, row) in t.stages.iter().enumerate() {
        let rate = f64::from(source_rate) * (1u64 << i) as f64;
        if let (f, Some(pinned)) = pass_edge(row, rate) {
            out.push(format!(
                "at {source_rate} Hz, stage {}'s pinned passband end comes to {pinned:.3} of its \
                 input Nyquist, outside {} to {}: it ends at {f} of the Nyquist instead",
                i + 1,
                PIN_FRACTION.0,
                PIN_FRACTION.1
            ));
        }
    }
    out
}

/// A stage's filter at its output rate, unit DC gain (the runtime
/// multiplies by 2 after zero-stuffing).
#[derive(Clone, Debug, PartialEq)]
pub enum StageFilter {
    /// Taps.
    Fir(Vec<f64>),
    /// Second-order sections, low Q first.
    Sections(Vec<iir::Section>),
    /// A fixed recursive table, direct form (`a[0]` = 1).
    Direct {
        b: &'static [f64],
        a: &'static [f64],
    },
}

impl StageFilter {
    /// The response at `w` radians per sample.
    pub fn response(&self, w: f64) -> C {
        match self {
            Self::Fir(h) => super::claim::response(h, w / (2.0 * PI)),
            Self::Sections(s) => iir::response(s, w),
            // The tables are high-order polynomials whose sums cancel near
            // their poles: Horner in double-double keeps the response to
            // the f64 rounding of the result.
            Self::Direct { b, a } => dd_ratio(b, a, w),
        }
    }

    /// The largest pole radius (0 for a FIR).
    pub fn pole_radius(&self) -> f64 {
        match self {
            Self::Fir(_) => 0.0,
            Self::Sections(s) => s.iter().map(iir::Section::pole_radius).fold(0.0, f64::max),
            Self::Direct { a, .. } => crate::upsampling::minphase::zeros(a)
                .map(|z| z.iter().map(|z| z.norm()).fold(0.0, f64::max))
                .unwrap_or(1.0),
        }
    }

    /// The pole angles and their distance to the unit circle (where a
    /// grid needs extra points).
    fn pole_angles(&self) -> Vec<(f64, f64)> {
        match self {
            Self::Fir(_) => Vec::new(),
            Self::Sections(s) => s
                .iter()
                .filter(|s| s.a[0] * s.a[0] < 4.0 * s.a[1])
                .map(|s| {
                    let r = s.a[1].sqrt();
                    ((-s.a[0] / (2.0 * r)).clamp(-1.0, 1.0).acos(), 1.0 - r)
                })
                .collect(),
            Self::Direct { a, .. } => crate::upsampling::minphase::zeros(a)
                .unwrap_or_default()
                .iter()
                .filter(|z| z.im > 0.0)
                .map(|z| (z.arg(), 1.0 - z.norm()))
                .collect(),
        }
    }

    /// The order (taps minus one for a FIR).
    pub fn order(&self) -> usize {
        match self {
            Self::Fir(h) => h.len().saturating_sub(1),
            Self::Sections(s) => s
                .iter()
                .map(|s| if s.a[1] == 0.0 && s.b[2] == 0.0 { 1 } else { 2 })
                .sum(),
            Self::Direct { a, .. } => a.len() - 1,
        }
    }

    /// One x2 stage over `x`: zero-stuffed by 2, filtered, times 2. A FIR
    /// gives the full convolution; a recursion runs on until its output
    /// has stayed under [`STAGE_QUIET_LEVEL`] of its peak for
    /// [`STAGE_QUIET_RUN`] samples after the input, `None` when it is still
    /// loud at sample `cap`.
    fn run(&self, x: &[f64], cap: usize) -> Option<Vec<f64>> {
        #[cfg(target_arch = "x86_64")]
        if crate::upsampling::presets::fma_available() {
            // SAFETY: the CPU supports FMA. The fused operations round as
            // the portable ones do: the same values, without a libm call
            // per multiply-add.
            return unsafe { self.run_fma(x, cap) };
        }
        self.run_with(x, cap)
    }

    #[cfg(target_arch = "x86_64")]
    #[target_feature(enable = "fma")]
    fn run_fma(&self, x: &[f64], cap: usize) -> Option<Vec<f64>> {
        self.run_with(x, cap)
    }

    #[inline(always)]
    fn run_with(&self, x: &[f64], cap: usize) -> Option<Vec<f64>> {
        let mut u = vec![0.0; 2 * x.len()];
        for (i, &v) in x.iter().enumerate() {
            u[2 * i] = 2.0 * v;
        }
        match self {
            Self::Fir(h) => Some(convolve(&u, h)),
            Self::Sections(s) => {
                let mut state = vec![[0.0f64; 2]; s.len()];
                recursion(&u, cap, |v| {
                    s.iter()
                        .zip(&mut state)
                        .fold(v, |v, (sec, st)| sec.step(st, v))
                })
            }
            Self::Direct { b, a } => {
                let n = a.len() - 1;
                let mut xs = vec![0.0f64; n + 1];
                let mut ys = vec![0.0f64; n + 1];
                recursion(&u, cap, |v| {
                    xs.rotate_right(1);
                    ys.rotate_right(1);
                    xs[0] = v;
                    let mut acc = 0.0f64;
                    for k in 0..=n {
                        acc = xs[k].mul_add(b[k], acc);
                    }
                    for k in 1..=n {
                        acc = (-ys[k]).mul_add(a[k], acc);
                    }
                    ys[0] = acc;
                    acc
                })
            }
        }
    }
}

/// `B(w) / A(w)`, each `sum c[k] e^{-jwk}` by Horner's rule in
/// double-double from one `e^{-jw}`. With hardware FMA the products are
/// split by it ([`super::ddouble::Fma`]), the same exact pairs as the
/// portable split.
fn dd_ratio(b: &[f64], a: &[f64], w: f64) -> C {
    #[cfg(target_arch = "x86_64")]
    if crate::upsampling::presets::fma_available() {
        // SAFETY: the CPU supports FMA.
        return unsafe { dd_ratio_fma(b, a, w) };
    }
    dd_ratio_with::<super::ddouble::Dekker>(b, a, w)
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "fma")]
fn dd_ratio_fma(b: &[f64], a: &[f64], w: f64) -> C {
    dd_ratio_with::<super::ddouble::Fma>(b, a, w)
}

#[inline(always)]
fn dd_ratio_with<P: super::ddouble::TwoProd>(b: &[f64], a: &[f64], w: f64) -> C {
    use super::ddouble::Dd;
    let (s, co) = Dd::new(-w).sin_cos();
    let horner = |c: &[f64]| {
        let (mut re, mut im) = (Dd::ZERO, Dd::ZERO);
        for &v in c.iter().rev() {
            (re, im) = (
                P::mul(re, co) - P::mul(im, s) + Dd::new(v),
                P::mul(re, s) + P::mul(im, co),
            );
        }
        C::new(re.to_f64(), im.to_f64())
    };
    horner(b) / horner(a)
}

/// Run `step` over `u`, then on zeros until quiet (see
/// [`StageFilter::run`]): `None` when a value is not finite or the last
/// loud one is at or past `cap`.
#[inline(always)]
fn recursion(u: &[f64], cap: usize, mut step: impl FnMut(f64) -> f64) -> Option<Vec<f64>> {
    let mut q = Quiet::new(u.len(), cap);
    loop {
        let i = q.y.len();
        if let Some(done) = q.push(step(u.get(i).copied().unwrap_or(0.0))) {
            return done;
        }
    }
}

/// A recursive stage's output collected until it is quiet
/// ([`StageFilter::run`]).
struct Quiet {
    y: Vec<f64>,
    input: usize,
    cap: usize,
    peak: f64,
    last_loud: usize,
}

impl Quiet {
    fn new(input: usize, cap: usize) -> Self {
        Self {
            y: Vec::with_capacity(input + STAGE_QUIET_RUN),
            input,
            cap,
            peak: 0.0,
            last_loud: 0,
        }
    }

    /// Take the next output sample: `Some` with the result once it is
    /// settled (`None` inside: not finite, or still loud at `cap`).
    #[inline(always)]
    fn push(&mut self, v: f64) -> Option<Option<Vec<f64>>> {
        let i = self.y.len();
        if !v.is_finite() {
            return Some(None);
        }
        self.peak = self.peak.max(v.abs());
        if v.abs() >= self.peak * STAGE_QUIET_LEVEL {
            self.last_loud = i;
        }
        self.y.push(v);
        if self.last_loud >= self.cap {
            return Some(None);
        }
        if self.y.len() >= self.input && self.y.len() - self.last_loud > STAGE_QUIET_RUN {
            let mut y = std::mem::take(&mut self.y);
            y.truncate(self.last_loud + 1);
            return Some(Some(y));
        }
        None
    }
}

/// The full convolution of `x` and `h` (direct when short, by FFT
/// otherwise).
#[inline(always)]
fn convolve(x: &[f64], h: &[f64]) -> Vec<f64> {
    let n = x.len() + h.len() - 1;
    if x.len().saturating_mul(h.len()) <= 1 << 22 {
        let mut y = vec![0.0; n];
        for (i, &xi) in x.iter().enumerate() {
            if xi != 0.0 {
                for (j, &hj) in h.iter().enumerate() {
                    y[i + j] = xi.mul_add(hj, y[i + j]);
                }
            }
        }
        return y;
    }
    let m = n.next_power_of_two();
    let mut planner = RealFftPlanner::<f64>::new();
    let fwd = planner.plan_fft_forward(m);
    let inv = planner.plan_fft_inverse(m);
    let spectrum = |v: &[f64]| {
        let mut buf = fwd.make_input_vec();
        buf[..v.len()].copy_from_slice(v);
        let mut out = fwd.make_output_vec();
        fwd.process(&mut buf, &mut out).expect("FFT buffers match");
        out
    };
    let (mut a, b) = (spectrum(x), spectrum(h));
    for (u, v) in a.iter_mut().zip(&b) {
        *u *= v / m as f64;
    }
    let mut y = inv.make_output_vec();
    inv.process(&mut a, &mut y).expect("FFT buffers match");
    y.truncate(n);
    y
}

/// One stage designed and scanned.
#[derive(Clone, Debug, PartialEq)]
pub struct Stage {
    pub filter: StageFilter,
    /// Its passband end, fraction of its input Nyquist.
    pub pass: f64,
    /// Where its stopband starts, fraction of its input Nyquist (1 for a
    /// fixed row and a Kaiser stage: the input Nyquist).
    pub stop_edge: f64,
    /// Largest passband deviation from 0 dB through `pass`, dB.
    pub pass_dev_db: f64,
    /// Smallest attenuation from the input Nyquist to the output Nyquist,
    /// dB.
    pub stop_db: f64,
    /// The gate on its impulse (two branches).
    pub safety: safety::Safety,
}

impl Stage {
    fn bytes(&self) -> usize {
        std::mem::size_of::<Self>()
            + match &self.filter {
                StageFilter::Fir(h) => 8 * h.len(),
                StageFilter::Sections(s) => s.len() * std::mem::size_of::<iir::Section>(),
                StageFilter::Direct { .. } => 0,
            }
    }
}

/// What a scan of one stage found: its largest passband deviation and its
/// smallest stopband attenuation, dB.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Scanned {
    pub pass_dev_db: f64,
    pub stop_db: f64,
}

/// Scan `f` over its passband `[0, pass]` and its stopband `[pi/2, pi]`
/// (radians per sample at its output rate): a grid of 2^14 points plus
/// each pole's angle and its neighbours at the pole's distance from the
/// circle, every grid peak near the band's largest refined.
pub fn scan_stage(f: &StageFilter, pass: f64) -> Scanned {
    let n = 1usize << GRID_LOG2;
    let mut extra: Vec<f64> = vec![pass, PI / 2.0, PI];
    for (theta, d) in f.pole_angles() {
        let d = d.max(1e-12);
        for m in [-4.0, -2.0, -1.0, -0.5, 0.0, 0.5, 1.0, 2.0, 4.0] {
            extra.push(theta + m * d);
        }
    }
    let band = |lo: f64, hi: f64| -> Vec<f64> {
        let mut w: Vec<f64> = (0..=n)
            .map(|k| lo + (hi - lo) * k as f64 / n as f64)
            .chain(extra.iter().copied().filter(|&w| w > lo && w < hi))
            .collect();
        w.sort_by(f64::total_cmp);
        w.dedup();
        w
    };
    let mag = |w: f64| f.response(w).norm();
    let dev = |w: f64| (20.0 * mag(w).log10()).abs();
    let scan = |w: &[f64], g: &(dyn Fn(f64) -> f64 + Sync)| {
        let v = if matches!(f, StageFilter::Fir(_)) {
            w.iter().map(|&x| g(x)).collect()
        } else {
            par_eval(w.len(), |i| g(w[i]))
        };
        band_max_of(w, &v, g, 0.5)
    };
    let pass_dev_db = scan(&band(0.0, pass), &dev);
    let stop = scan(&band(PI / 2.0, PI), &mag);
    Scanned {
        pass_dev_db,
        stop_db: -20.0 * stop.log10(),
    }
}

/// The largest `g` over the sorted points `w`, given `v[i] = g(w[i])`: the
/// grid's peaks within `slack` (a fraction) of its largest value refined
/// by golden-section search between their neighbours.
fn band_max_of(w: &[f64], v: &[f64], g: impl Fn(f64) -> f64, slack: f64) -> f64 {
    let top = v.iter().copied().fold(0.0, f64::max);
    if !top.is_finite() {
        return f64::INFINITY;
    }
    let mut peaks: Vec<usize> = (0..v.len())
        .filter(|&i| {
            let left = i == 0 || v[i] >= v[i - 1];
            let right = i + 1 == v.len() || v[i] >= v[i + 1];
            left && right && v[i] >= top * (1.0 - slack)
        })
        .collect();
    peaks.sort_by(|&a, &b| v[b].total_cmp(&v[a]));
    peaks.truncate(MAX_PEAKS);
    let mut best = top;
    for i in peaks {
        let lo = w[i.saturating_sub(1)];
        let hi = w[(i + 1).min(w.len() - 1)];
        best = best.max(golden(&g, lo, hi));
    }
    best
}

/// The index of the largest of `v` (the last of equals, as
/// [`Iterator::max_by`]; 0 when empty).
fn last_max(v: &[f64]) -> usize {
    (0..v.len())
        .max_by(|&a, &b| v[a].total_cmp(&v[b]))
        .unwrap_or(0)
}

/// The maximum of `g` on `[lo, hi]` by golden-section search (a unimodal
/// bracket), and the ends.
fn golden(g: &impl Fn(f64) -> f64, lo: f64, hi: f64) -> f64 {
    const R: f64 = 0.618_033_988_749_894_8;
    let (mut a, mut b) = (lo, hi);
    let mut c = b - R * (b - a);
    let mut d = a + R * (b - a);
    let (mut gc, mut gd) = (g(c), g(d));
    let mut best = g(lo).max(g(hi)).max(gc).max(gd);
    for _ in 0..48 {
        if gc > gd {
            b = d;
            d = c;
            gd = gc;
            c = b - R * (b - a);
            gc = g(c);
            best = best.max(gc);
        } else {
            a = c;
            c = d;
            gc = gd;
            d = a + R * (b - a);
            gd = g(d);
            best = best.max(gd);
        }
    }
    best
}

/// A Kaiser windowed sinc for one x2 stage: passband to `pass` of the
/// input Nyquist, stopband from the input Nyquist, `n` taps (odd), Kaiser
/// `beta`, unit DC gain; made minimum phase by checked zero reflection.
pub fn kaiser(n: usize, pass: f64, beta: f64, phase: TunablePhase) -> Result<Vec<f64>, String> {
    // Cycles per sample at the stage output rate: the cutoff midway
    // between the passband end and the input Nyquist (a quarter).
    let fc = (pass / 4.0 + 0.25) / 2.0;
    let w = crate::math::window::kaiser(n, beta);
    let c = (n - 1) as f64 / 2.0;
    let mut h: Vec<f64> = w
        .iter()
        .enumerate()
        .map(|(k, &wk)| {
            let x = 2.0 * fc * (k as f64 - c);
            let s = if x == 0.0 {
                1.0
            } else {
                (PI * x).sin() / (PI * x)
            };
            2.0 * fc * s * wk
        })
        .collect();
    let sum: f64 = h.iter().sum();
    h.iter_mut().for_each(|v| *v /= sum);
    if phase == TunablePhase::Minimum {
        let contract = crate::upsampling::minphase::Contract {
            kaiser_beta: beta,
            stopband_edge: 0.25,
        };
        h = crate::upsampling::minphase::minimum_phase(&h, &contract)
            .map_err(|e| e.to_string())?
            .kernel;
        let sum: f64 = h.iter().sum();
        h.iter_mut().for_each(|v| *v /= sum);
    }
    Ok(h)
}

/// The length Kaiser's formula gives a stage with passband to `pass` and
/// `a` dB down from the input Nyquist (odd).
pub fn kaiser_taps(pass: f64, a: f64) -> usize {
    let df = (1.0 - pass) / 4.0;
    let n = ((a - 7.95) / (14.36 * df)).ceil().max(3.0) as usize + 1;
    n | 1
}

/// The cache key of row `row` at the resolved passband end `pass`.
fn stage_key(row: &TunableStage, pass: f64) -> String {
    format!("tunable stage {row:?} x2 pass {pass:?} {ARITHMETIC}")
}

/// Design and scan stage `i` (`row`, its passband end resolved to
/// `pass`), cached ([`kernel_cache::coefficients`]).
pub fn stage(i: usize, row: &TunableStage, pass: f64) -> Result<Arc<Stage>, DesignError> {
    kernel_cache::coefficients(stage_key(row, pass), || {
        let s = design_stage(i, row, pass)?;
        let bytes = s.bytes();
        Ok((s, bytes))
    })
}

fn design_stage(i: usize, row: &TunableStage, pass: f64) -> Result<Stage, DesignError> {
    let n = i + 1;
    let wp = PI * pass / 2.0;
    let (filter, stop_edge, limits) = match *row {
        TunableStage::Fixed { stage } => {
            let p = preset(stage);
            let filter = match cascade::recursive_table(p, 2) {
                Some((b, a)) => StageFilter::Direct { b, a },
                None => StageFilter::Fir(
                    cascade::stage_kernel(p, 2).map_err(|e| DesignError::Failed(e.to_string()))?,
                ),
            };
            (filter, 1.0, None)
        }
        TunableStage::Kaiser { phase, stop_db, .. } => {
            let a = stop_db + STOP_MARGIN_DB;
            let beta = crate::math::window::kaiser_beta_for_attenuation(a);
            // The derived ripple: a Kaiser design ripples by its stopband
            // level in both bands.
            let ripple = 20.0 * (1.0 + 2.0 * 10f64.powf(-stop_db / 20.0)).log10();
            let mut taps = kaiser_taps(pass, a);
            loop {
                if taps > KAISER_MAX_TAPS {
                    return Err(stage_error(
                        i,
                        "passband_end",
                        format!(
                            "Stage {n} exceeds {KAISER_MAX_TAPS} taps ({taps} needed for {stop_db} \
                             dB from {pass} of its input Nyquist). Widen the transition or lower \
                             the depth."
                        ),
                    ));
                }
                let h = kaiser(taps, pass, beta, phase)
                    .map_err(|e| stage_error(i, "phase", format!("Stage {n}: {e}")))?;
                let f = StageFilter::Fir(h);
                let s = scan_stage(&f, wp);
                if s.stop_db >= stop_db && s.pass_dev_db <= ripple {
                    break (f, 1.0, Some((ripple, stop_db)));
                }
                taps = (taps + (taps / 32).max(2)) | 1;
            }
        }
        TunableStage::Elliptic {
            order,
            ripple_db,
            stop_db,
            ..
        }
        | TunableStage::InverseChebyshev {
            order,
            ripple_db,
            stop_db,
            ..
        } => {
            let family = if matches!(row, TunableStage::Elliptic { .. }) {
                iir::Family::Elliptic
            } else {
                iir::Family::InverseChebyshev
            };
            let d = iir::design(
                family,
                order as usize,
                wp,
                ripple_db,
                stop_db + STOP_MARGIN_DB,
                PI / 2.0,
            )
            .map_err(|e| match e {
                iir::IirError::StopEdge { edge } => stage_error(
                    i,
                    "order",
                    format!(
                        "Stage {n} needs a higher order or a lower passband end: at order {order} \
                         its {stop_db} dB stopband starts at {:.3} of its input Nyquist, past the \
                         Nyquist",
                        edge / (PI / 2.0)
                    ),
                ),
                iir::IirError::Unstable { radius } => stage_error(
                    i,
                    "order",
                    format!(
                        "Stage {n}'s sections are not stable in f64 (a pole at radius \
                         {radius:.15}): lower the order or widen the transition"
                    ),
                ),
                iir::IirError::NonFinite => stage_error(
                    i,
                    "order",
                    format!(
                        "Stage {n} could not be designed: its poles or coefficients are not \
                         finite"
                    ),
                ),
            })?;
            (
                StageFilter::Sections(d.sections),
                d.stop_edge / (PI / 2.0),
                Some((ripple_db, stop_db)),
            )
        }
    };
    let s = scan_stage(&filter, wp);
    if let Some((ripple, depth)) = limits {
        // The scan's own rounding: far below any limit.
        const TOL_DB: f64 = 1e-6;
        if s.pass_dev_db.is_nan() || s.pass_dev_db > ripple + TOL_DB {
            let field = if matches!(row, TunableStage::Kaiser { .. }) {
                "passband_end"
            } else {
                "ripple_db"
            };
            return Err(stage_error(
                i,
                field,
                format!(
                    "Stage {n} deviates by {:.4} dB in its passband, more than its {ripple} dB",
                    s.pass_dev_db
                ),
            ));
        }
        if s.stop_db.is_nan() || s.stop_db < depth - TOL_DB {
            return Err(stage_error(
                i,
                "stop_db",
                format!(
                    "Stage {n} reaches only {:.2} dB of its {depth} dB stopband",
                    s.stop_db
                ),
            ));
        }
    }
    let h = stage_impulse(&filter, i)?;
    let safety =
        safety::check_impulse(&h, 2).map_err(|e| stage_error(i, "", format!("Stage {n}: {e}")))?;
    Ok(Stage {
        filter,
        pass,
        stop_edge,
        pass_dev_db: s.pass_dev_db,
        stop_db: s.stop_db,
        safety,
    })
}

/// Stage `i` of `t` alone, as the whole list from `source_rate` designs it
/// ([`stage`], its passband end resolved at its own input rate): the stage
/// and its response to one input sample at its output rate, times 2 (what
/// an upsampler by 2 emits for a unit impulse).
pub fn stage_alone(
    t: &TunableCascade,
    source_rate: u32,
    i: usize,
) -> Result<(Arc<Stage>, Vec<f64>), DesignError> {
    let row = t.stages.get(i).ok_or_else(|| {
        DesignError::Failed(format!(
            "the list has {} stages, no stage {}",
            t.stages.len(),
            i + 1
        ))
    })?;
    let (pass, _) = pass_edge(row, f64::from(source_rate) * (1u64 << i) as f64);
    let s = stage(i, row, pass)?;
    let h = stage_impulse(&s.filter, i)?;
    Ok((s, h))
}

/// A stage's response to one input sample (at its output rate, times 2),
/// within the longest span any stage position allows (the clocked cascade
/// holds each position to its own).
fn stage_impulse(f: &StageFilter, i: usize) -> Result<Vec<f64>, DesignError> {
    let cap = QUIET_FRAMES << audivane_protocol::design::TUNABLE_MAX_STAGES;
    f.run(&[1.0], cap).ok_or_else(|| {
        stage_error(
            i,
            "order",
            format!(
                "Stage {} rings too long: its response is not quiet within {cap} samples",
                i + 1,
            ),
        )
    })
}

/// A whole tunable cascade designed and checked from one source rate.
#[derive(Clone, Debug, PartialEq)]
pub struct Designed {
    pub stages: Vec<Arc<Stage>>,
    pub source_rate: u32,
    pub ratio: usize,
    /// Peak of the clocked impulse, output frames.
    pub peak_at: usize,
    /// The block delay of the FIR stages, output frames (each at its own
    /// output rate, stretched by the stages after it).
    pub buffering: usize,
    /// Latency the runtime reports: `peak_at + buffering`.
    pub delay: usize,
    /// Impulse span with the buffering, output frames.
    pub span: usize,
    /// The lowest pass edge, Hz, and the largest deviation through it, dB.
    pub pass_hz: f64,
    pub pass_dev_db: f64,
    /// The smallest image attenuation from the source Nyquist to the
    /// output Nyquist, dB, and where.
    pub image_db: f64,
    pub image_hz: f64,
    /// The stage most responsible for the passband deviation and for the
    /// shallowest image.
    pub pass_stage: usize,
    pub image_stage: usize,
    /// The gate on the clocked impulse, its bounded-input peak including
    /// the residual past quiet.
    pub safety: safety::Safety,
    /// The residual past quiet, bounded from the pole radii (L1, relative
    /// to unity gain).
    pub residual_l1: f64,
    /// For a list with fixed rows whose images are shallower than
    /// [`FIXED_IMAGE_WARN_DB`]: the warning, naming the stage.
    pub image_warning: Option<String>,
    /// Each pinned passband end that does not fit its stage ([`notes`]).
    pub notes: Vec<String>,
}

impl Designed {
    /// The wire report ([`audivane_protocol::design::TunableReport`]) of
    /// this design of `t`.
    pub fn report(&self, t: &TunableCascade) -> audivane_protocol::design::TunableReport {
        use audivane_protocol::design::{TunableReport, TunableStageReport};
        let requested = t
            .stages
            .iter()
            .enumerate()
            .filter_map(|(i, r)| match *r {
                TunableStage::Kaiser { stop_db, .. }
                | TunableStage::Elliptic { stop_db, .. }
                | TunableStage::InverseChebyshev { stop_db, .. } => Some((i, stop_db)),
                TunableStage::Fixed { .. } => None,
            })
            .fold(None, |m: Option<(usize, f64)>, (i, db)| match m {
                Some((_, best)) if best <= db => m,
                _ => Some((i, db)),
            });
        let sat = |v: usize| u32::try_from(v).unwrap_or(u32::MAX);
        TunableReport {
            requested_db: requested.map(|r| r.1),
            requested_stage: requested.map(|r| r.0 as u32),
            image_db: self.image_db,
            image_hz: self.image_hz,
            image_stage: self.image_stage as u32,
            pass_hz: self.pass_hz,
            pass_dev_db: self.pass_dev_db,
            pass_stage: self.pass_stage as u32,
            bounded_peak_db: self.safety.l1_db,
            delay_frames: sat(self.delay),
            span_frames: sat(self.span),
            image_warning: self.image_warning.clone(),
            notes: self.notes.clone(),
            stages: self
                .stages
                .iter()
                .enumerate()
                .map(|(i, s)| TunableStageReport {
                    input_rate: sat(self.source_rate as usize * (1 << i)),
                    order: sat(s.filter.order()),
                    taps: match &s.filter {
                        StageFilter::Fir(h) => Some(sat(h.len())),
                        _ => None,
                    },
                    passband_end: s.pass,
                    pass_dev_db: s.pass_dev_db,
                    stop_edge: s.stop_edge,
                    stop_db: s.stop_db,
                    bounded_peak_db: s.safety.l1_db,
                })
                .collect(),
        }
    }
}

/// The wire report of `d` from `source_rate` when it is a tunable cascade
/// that builds there ([`designed`], kept); `None` for other designs and a
/// list of identical fixed rows (its preset).
pub fn report(
    d: &FilterDesign,
    source_rate: u32,
) -> Option<audivane_protocol::design::TunableReport> {
    let FilterDesign::TunableCascade(t) = d else {
        return None;
    };
    if legacy(t).is_some() {
        return None;
    }
    designed(t, source_rate).ok().map(|r| r.report(t))
}

fn designed_key(t: &TunableCascade, source_rate: u32) -> String {
    format!("tunable cascade {t:?} from {source_rate} {ARITHMETIC}")
}

/// Design and check `t` from `source_rate` (gates 2 to 4). The verdict,
/// a refusal too, is kept by the list and the rate
/// ([`kernel_cache::verdict`]): the preflight ([`preflight`]), the config
/// check, the rate masks, the admission and the build read one result.
pub fn designed(t: &TunableCascade, source_rate: u32) -> Result<Arc<Designed>, DesignError> {
    kernel_cache::verdict(designed_key(t, source_rate), || {
        let _held = hooks::wait();
        design_cascade(t, source_rate)
    })
}

/// [`designed`]'s verdict when it is kept, without designing.
pub fn kept(t: &TunableCascade, source_rate: u32) -> Option<Result<Arc<Designed>, DesignError>> {
    kernel_cache::kept_verdict(&designed_key(t, source_rate))
}

/// The source rates `t` can land at: each engine rate whose `2^rows`
/// multiple is an output rate. Empty for a list of identical fixed rows
/// (its preset runs it) and for one outside 1 to 6 rows.
pub fn landing_rates(t: &TunableCascade) -> Vec<u32> {
    let Some(ratio) = t.ratio() else {
        return Vec::new();
    };
    if t.legacy().is_some() {
        return Vec::new();
    }
    audivane_protocol::ALLOWED_RATES
        .iter()
        .copied()
        .filter(|&r| {
            u32::try_from(u64::from(r) * u64::from(ratio))
                .is_ok_and(audivane_protocol::is_output_rate)
        })
        .collect()
}

/// Preflight: design every list of `lists` at each source rate it can land at
/// ([`landing_rates`]) on [`budget::build_threads`] workers ([`Permits`]), so
/// the checks that follow find
/// their verdicts kept. The caller runs it before it takes a lock the
/// control path shares; a verdict already kept costs a lookup.
pub fn preflight(lists: &[TunableCascade]) {
    let mut jobs: Vec<(&TunableCascade, u32)> = Vec::new();
    for t in lists {
        for rate in landing_rates(t) {
            if !jobs.iter().any(|&(u, r)| u == t && r == rate) && kept(t, rate).is_none() {
                jobs.push((t, rate));
            }
        }
    }
    if jobs.is_empty() {
        return;
    }
    par_map(jobs.len(), true, |i| {
        let (t, rate) = jobs[i];
        let _ = designed(t, rate);
    });
}

/// Test hooks: hold cold designs, count them.
#[doc(hidden)]
pub mod hooks {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

    static HOLD: RwLock<()> = RwLock::new(());
    static STARTED: AtomicUsize = AtomicUsize::new(0);

    /// Cold designs ([`super::designed`] misses) wait while the guard
    /// lives.
    pub fn hold() -> RwLockWriteGuard<'static, ()> {
        HOLD.write().unwrap_or_else(|e| e.into_inner())
    }

    /// Cold designs started in this process (waiting ones included).
    pub fn started() -> usize {
        STARTED.load(Ordering::SeqCst)
    }

    pub(super) fn wait() -> RwLockReadGuard<'static, ()> {
        STARTED.fetch_add(1, Ordering::SeqCst);
        HOLD.read().unwrap_or_else(|e| e.into_inner())
    }
}

fn design_cascade(t: &TunableCascade, source_rate: u32) -> Result<Designed, DesignError> {
    super::check::check(&FilterDesign::TunableCascade(t.clone())).map_err(DesignError::Field)?;
    let n = t.stages.len();
    let fs = f64::from(source_rate);
    let notes = notes(t, source_rate);
    let parallel = budget::build_threads() > 1;
    // Each stage on its own worker (they share nothing); the first refusal
    // in order reported.
    let designs = par_map(n, parallel, |i| {
        let (pass, _) = pass_edge(&t.stages[i], fs * (1u64 << i) as f64);
        stage(i, &t.stages[i], pass)
    });
    let mut stages = Vec::with_capacity(n);
    for d in designs {
        stages.push(d?);
    }
    let stages = &stages;
    std::thread::scope(|sc| {
        // The stage grids' product meanwhile: it needs only the stages.
        let product = Job::start(sc, parallel, move || stage_product(stages));
        check_cascade(t, source_rate, stages, notes, sc, parallel, product)
    })
}

/// The stages' responses on the common frequency grid of [`design_cascade`]
/// (step `fs / 2^(GRID_LOG2 - 1)`, from 0 to the output Nyquist), each
/// stage periodic at its own output rate, multiplied.
fn stage_product(stages: &[Arc<Stage>]) -> Vec<f64> {
    let n = stages.len();
    let n_last = 1usize << (GRID_LOG2 as usize + n - 1);
    let grids: Vec<Vec<f64>> = stages
        .iter()
        .enumerate()
        .map(|(i, s)| stage_grid(&s.filter, 1 << (GRID_LOG2 as usize + i)))
        .collect();
    (0..n_last / 2 + 1)
        .map(|k| {
            grids
                .iter()
                .enumerate()
                .map(|(i, g)| {
                    let m = 1usize << (GRID_LOG2 as usize + i);
                    let j = k % m;
                    g[j.min(m - j)]
                })
                .product()
        })
        .collect()
}

/// Workers the tunable designs may run beside their callers, all designs
/// in the process together: [`budget::build_threads`] less one (the
/// caller works too). Each spawned worker holds one until it is done, so
/// nested fan-out (a preflight over lists and rates, each design's stages,
/// each stage's scans) never multiplies the pool; a level that finds none
/// free runs in place.
struct Permits(usize);

static PERMITS_USED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Permits {
    /// Up to `want` permits, as many as are free (possibly none).
    fn take(want: usize) -> Self {
        use std::sync::atomic::Ordering;
        let cap = budget::build_threads().saturating_sub(1);
        let mut used = PERMITS_USED.load(Ordering::Relaxed);
        loop {
            let got = want.min(cap.saturating_sub(used));
            if got == 0 {
                return Self(0);
            }
            match PERMITS_USED.compare_exchange_weak(
                used,
                used + got,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Self(got),
                Err(now) => used = now,
            }
        }
    }

    /// One of these permits as its own (for one worker).
    fn split_one(&mut self) -> Self {
        debug_assert!(self.0 > 0);
        self.0 -= 1;
        Self(1)
    }
}

impl Drop for Permits {
    fn drop(&mut self) {
        if self.0 > 0 {
            PERMITS_USED.fetch_sub(self.0, std::sync::atomic::Ordering::AcqRel);
        }
    }
}

/// Work started on a scoped worker when a [`Permits`] one is free, else
/// done in place.
enum Job<'s, T> {
    Running(std::thread::ScopedJoinHandle<'s, T>),
    Done(T),
}

impl<'s, T: Send + 's> Job<'s, T> {
    fn start<'e>(
        sc: &'s std::thread::Scope<'s, 'e>,
        parallel: bool,
        f: impl FnOnce() -> T + Send + 's,
    ) -> Self {
        let mut permit = if parallel {
            Permits::take(1)
        } else {
            Permits(0)
        };
        if permit.0 == 1 {
            let permit = permit.split_one();
            Self::Running(sc.spawn(move || {
                let _permit = permit;
                f()
            }))
        } else {
            Self::Done(f())
        }
    }

    fn join(self) -> T {
        match self {
            Self::Running(h) => h.join().unwrap_or_else(|p| std::panic::resume_unwind(p)),
            Self::Done(v) => v,
        }
    }
}

/// `f(0) .. f(n - 1)` in order, on this thread and, when `parallel`, as
/// many scoped workers as [`Permits`] are free (up to `n - 1`).
fn par_map<R: Send>(n: usize, parallel: bool, f: impl Fn(usize) -> R + Sync) -> Vec<R> {
    let mut permits = if parallel && n > 1 {
        Permits::take(n - 1)
    } else {
        Permits(0)
    };
    if permits.0 == 0 {
        return (0..n).map(f).collect();
    }
    let next = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<std::sync::Mutex<Option<R>>> =
        (0..n).map(|_| std::sync::Mutex::new(None)).collect();
    let work = || {
        loop {
            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if i >= n {
                break;
            }
            let r = f(i);
            *slots[i].lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
        }
    };
    std::thread::scope(|sc| {
        let handles: Vec<_> = (0..permits.0)
            .map(|_| {
                let permit = permits.split_one();
                sc.spawn(|| {
                    // Given back as soon as this worker runs out of work.
                    let _permit = permit;
                    work();
                })
            })
            .collect();
        work();
        for h in handles {
            h.join().unwrap_or_else(|p| std::panic::resume_unwind(p));
        }
    });
    slots
        .into_iter()
        .map(|s| {
            s.into_inner()
                .unwrap_or_else(|e| e.into_inner())
                .expect("every job ran")
        })
        .collect()
}

/// Gates 3 and 4 of [`design_cascade`] over its designed `stages`, with
/// `product` ([`stage_product`]) running on `sc`.
#[allow(clippy::too_many_arguments)]
fn check_cascade<'s, 'e>(
    t: &TunableCascade,
    source_rate: u32,
    stages: &'s [Arc<Stage>],
    notes: Vec<String>,
    sc: &'s std::thread::Scope<'s, 'e>,
    parallel: bool,
    product: Job<'s, Vec<f64>>,
) -> Result<Designed, DesignError> {
    let n = stages.len();
    let ratio = 1usize << n;
    let fs = f64::from(source_rate);

    // The clocked impulse.
    let mut x = vec![1.0];
    for (i, s) in stages.iter().enumerate() {
        let cap = QUIET_FRAMES << (i + 1);
        x = s.filter.run(&x, cap).ok_or_else(|| {
            stage_error(
                i,
                "order",
                format!(
                    "Stage {} rings too long: the cascade is not quiet within {} frames",
                    i + 1,
                    QUIET_FRAMES * ratio
                ),
            )
        })?;
    }
    let peak = x.iter().fold(0.0f64, |m, v| m.max(v.abs()));
    let last = x
        .iter()
        .rposition(|v| v.abs() >= peak * QUIET_LEVEL)
        .unwrap_or(0);
    x.truncate(last + 1);
    if x.len() > QUIET_FRAMES * ratio {
        let worst = (0..n)
            .max_by(|&a, &b| {
                stages[a]
                    .filter
                    .pole_radius()
                    .total_cmp(&stages[b].filter.pole_radius())
            })
            .unwrap_or(0);
        return Err(stage_error(
            worst,
            "order",
            format!(
                "the cascade rings for {} frames, more than {}: stage {} decays slowest",
                x.len(),
                QUIET_FRAMES * ratio,
                worst + 1
            ),
        ));
    }
    let peak_at = x.iter().position(|v| v.abs() == peak).unwrap_or(0);
    // Past quiet each recursive stage decays at least as fast as its
    // largest pole, at its own rate: per output frame `r^(2^(i+1)/ratio)`.
    let r_out = stages
        .iter()
        .enumerate()
        .map(|(i, s)| {
            s.filter
                .pole_radius()
                .powf((1u64 << (i + 1)) as f64 / ratio as f64)
        })
        .fold(0.0f64, f64::max);
    let residual_l1 = if r_out > 0.0 {
        n as f64 * peak * QUIET_LEVEL / (1.0 - r_out)
    } else {
        0.0
    };
    let mut buffering = 0;
    for (i, s) in stages.iter().enumerate() {
        if let StageFilter::Fir(h) = &s.filter {
            let block = h.len().div_ceil(2).next_power_of_two().max(8);
            buffering += 2 * block * (ratio >> (i + 1));
        }
    }

    let n_last = 1usize << (GRID_LOG2 as usize + n - 1);
    let bins = n_last / 2 + 1;
    // The gate on the clocked impulse meanwhile.
    let x = Arc::new(x);
    let gate = {
        let x = x.clone();
        Job::start(sc, parallel, move || safety::check_impulse(&x, ratio))
    };
    let hz = |k: usize| k as f64 * fs * ratio as f64 / n_last as f64;
    // The clocked impulse's spectrum on the same grid: its DFT at
    // `2 pi k / n_last` is that of the impulse folded modulo `n_last`.
    let clocked = {
        let mut planner = RealFftPlanner::<f64>::new();
        let fft = planner.plan_fft_forward(n_last);
        let mut buf = fft.make_input_vec();
        for chunk in x.chunks(n_last) {
            for (b, &v) in buf.iter_mut().zip(chunk) {
                *b += v;
            }
        }
        let mut out = fft.make_output_vec();
        fft.process(&mut buf, &mut out).expect("FFT buffers match");
        out.iter()
            .map(|c| c.norm() / ratio as f64)
            .collect::<Vec<f64>>()
    };
    let product = product.join();
    let agree_abs = if stages
        .iter()
        .any(|s| matches!(s.filter, StageFilter::Direct { .. }))
    {
        AGREE_ABS_DIRECT
    } else {
        AGREE_ABS
    };
    for (k, (&a, &b)) in product.iter().zip(&clocked).enumerate() {
        if (a - b).abs() > agree_abs + AGREE_REL * a.max(b) {
            return Err(DesignError::Field(FieldError {
                path: "design.stages".into(),
                message: format!(
                    "the stages' product ({a:.6e}) and the clocked impulse ({b:.6e}) disagree at \
                     {:.1} Hz",
                    hz(k)
                ),
            }));
        }
    }
    // On the grid, the worse of the two; between grid points (the refined
    // peaks) the product.
    let step_hz = hz(1);
    let on_grid = |f_hz: f64| -> Option<usize> {
        let k = (f_hz / step_hz).round();
        ((f_hz - k * step_hz).abs() <= 1e-9 * step_hz && (k as usize) < bins).then_some(k as usize)
    };
    let product_at = |f_hz: f64| -> f64 {
        stages
            .iter()
            .enumerate()
            .map(|(i, s)| {
                let rate = fs * (1u64 << (i + 1)) as f64;
                s.filter.response(2.0 * PI * f_hz / rate).norm()
            })
            .product()
    };
    // The deviation from unity that is worse, of the stage product `p` and
    // the clocked impulse `c` at a grid point `f_hz`.
    let worse = |f_hz: f64, p: f64, c: f64| -> f64 {
        if (c.ln()).abs() > (p.ln()).abs() && f_hz < fs / 2.0 {
            c
        } else if f_hz >= fs / 2.0 {
            p.max(c)
        } else {
            p
        }
    };
    let direct = |f_hz: f64| -> f64 {
        let p = product_at(f_hz);
        match on_grid(f_hz) {
            Some(k) => worse(f_hz, p, clocked[k]),
            None => p,
        }
    };
    // `direct` at sorted points: on the grid from the stage grids' product
    // (the stages' responses there, as the agreement check compared them),
    // evaluated elsewhere.
    let direct_at = |w: &[f64]| -> Vec<f64> {
        w.iter()
            .map(|&f_hz| match on_grid(f_hz) {
                Some(k) => worse(f_hz, product[k], clocked[k]),
                None => product_at(f_hz),
            })
            .collect()
    };

    // Every stage's pole angles and their neighbours, in Hz at the output
    // (each stage repeats at its own rate, mirrored): a ripple narrower
    // than the grid step peaks there.
    let final_nyquist = fs * ratio as f64 / 2.0;
    let mut poles_hz: Vec<f64> = Vec::new();
    for (i, s) in stages.iter().enumerate() {
        let rate = fs * (1u64 << (i + 1)) as f64;
        for (theta, d) in s.filter.pole_angles() {
            let d = d.max(1e-12);
            for m in [-2.0, -1.0, -0.5, 0.0, 0.5, 1.0, 2.0] {
                let f = (theta + m * d) / (2.0 * PI) * rate;
                let mut base = 0.0;
                while base - f <= final_nyquist {
                    for g in [base + f, base - f] {
                        if (0.0..=final_nyquist).contains(&g) {
                            poles_hz.push(g);
                        }
                    }
                    base += rate;
                }
            }
        }
    }
    let with_poles = |mut w: Vec<f64>, lo: f64, hi: f64| -> Vec<f64> {
        w.extend(poles_hz.iter().copied().filter(|&f| f >= lo && f <= hi));
        w.sort_by(f64::total_cmp);
        w.dedup();
        w
    };

    // The passband through the lowest pass edge.
    let pass_hz = stages
        .iter()
        .enumerate()
        .map(|(i, s)| s.pass * fs * (1u64 << i) as f64 / 2.0)
        .fold(f64::INFINITY, f64::min);
    let k_pass = ((pass_hz / hz(1)).floor() as usize).min(bins - 1);
    let mut wpass: Vec<f64> = (0..=k_pass).map(hz).collect();
    wpass.push(pass_hz);
    let wpass = with_poles(wpass, 0.0, pass_hz);
    let dev = |f: f64| (20.0 * direct(f).log10()).abs();
    let dev_pass: Vec<f64> = direct_at(&wpass)
        .into_iter()
        .map(|g| (20.0 * g.log10()).abs())
        .collect();
    let pass_dev_db = band_max_of(&wpass, &dev_pass, dev, 0.5);
    let worst_pass = wpass[last_max(&dev_pass)];
    let pass_stage = most(stages, fs, worst_pass, |g| (20.0 * g.log10()).abs());
    if pass_dev_db.is_nan() || pass_dev_db > MAX_RIPPLE_DB {
        let field = pass_field(&t.stages[pass_stage]);
        return Err(stage_error(
            pass_stage,
            field,
            format!(
                "the cascade's passband deviates by {pass_dev_db:.3} dB through {pass_hz:.0} Hz, \
                 more than {MAX_RIPPLE_DB} dB: stage {} contributes most",
                pass_stage + 1
            ),
        ));
    }

    // The images from the source Nyquist to the output Nyquist.
    let k_img = (fs / 2.0 / hz(1)).ceil() as usize;
    let mut wimg: Vec<f64> = (k_img..bins).map(hz).collect();
    wimg.insert(0, fs / 2.0);
    let wimg = with_poles(wimg, fs / 2.0, final_nyquist);
    let img = direct_at(&wimg);
    let image = band_max_of(&wimg, &img, direct, 0.5);
    let image_db = -20.0 * image.log10();
    let image_hz = wimg[last_max(&img)];
    // The stage whose stopband covers the shallowest image: the one that
    // attenuates it most.
    let image_stage = most(stages, fs, image_hz, |g| -g.log10());
    let fixed = t
        .stages
        .iter()
        .any(|r| matches!(r, TunableStage::Fixed { .. }));
    let mut image_warning = None;
    if fixed {
        if image_db < FIXED_IMAGE_WARN_DB {
            image_warning = Some(format!(
                "the images reach -{image_db:.1} dB at {image_hz:.0} Hz, above -{} dB: stage {}'s \
                 fixed filter is shallow there",
                FIXED_IMAGE_WARN_DB,
                image_stage + 1
            ));
        }
    } else {
        let weakest = t
            .stages
            .iter()
            .filter_map(|r| match *r {
                TunableStage::Kaiser { stop_db, .. }
                | TunableStage::Elliptic { stop_db, .. }
                | TunableStage::InverseChebyshev { stop_db, .. } => Some(stop_db),
                TunableStage::Fixed { .. } => None,
            })
            .fold(f64::INFINITY, f64::min);
        if image_db.is_nan() || image_db < weakest {
            return Err(stage_error(
                image_stage,
                "stop_db",
                format!(
                    "the cascade's images reach -{image_db:.2} dB at {image_hz:.0} Hz, short of \
                     the {weakest} dB its stages ask for: stage {} covers that band",
                    image_stage + 1
                ),
            ));
        }
    }

    let mut gate = gate.join().map_err(|e| {
        DesignError::Field(FieldError {
            path: "design.stages".into(),
            message: format!("the whole cascade: {e}"),
        })
    })?;
    if residual_l1 > 0.0 {
        let l1 = 10f64.powf(gate.l1_db / 20.0) + residual_l1;
        gate.l1_db = 20.0 * l1.log10();
    }
    Ok(Designed {
        stages: stages.to_vec(),
        source_rate,
        ratio,
        peak_at,
        buffering,
        delay: peak_at + buffering,
        span: buffering + x.len(),
        pass_hz,
        pass_dev_db,
        image_db,
        image_hz,
        pass_stage,
        image_stage,
        safety: gate,
        residual_l1,
        image_warning,
        notes,
    })
}

/// The field a passband refusal of `row` is about.
fn pass_field(row: &TunableStage) -> &'static str {
    match row {
        TunableStage::Fixed { .. } => "stage",
        TunableStage::Kaiser { .. } => "passband_end",
        _ => "ripple_db",
    }
}

/// The stage with the largest `score` of its gain at `f_hz`.
fn most(stages: &[Arc<Stage>], fs: f64, f_hz: f64, score: impl Fn(f64) -> f64) -> usize {
    (0..stages.len())
        .max_by(|&a, &b| {
            let g = |i: usize| {
                let rate = fs * (1u64 << (i + 1)) as f64;
                score(stages[i].filter.response(2.0 * PI * f_hz / rate).norm())
            };
            g(a).total_cmp(&g(b))
        })
        .unwrap_or(0)
}

/// `|H|` of `f` at `k 2 pi / n`, `k = 0 ..= n / 2`.
fn stage_grid(f: &StageFilter, n: usize) -> Vec<f64> {
    match f {
        StageFilter::Fir(h) => {
            let mut planner = RealFftPlanner::<f64>::new();
            let fft = planner.plan_fft_forward(n);
            let mut buf = fft.make_input_vec();
            for (j, &v) in h.iter().enumerate() {
                buf[j % n] += v;
            }
            let mut out = fft.make_output_vec();
            fft.process(&mut buf, &mut out).expect("FFT buffers match");
            out.iter().map(|c| c.norm()).collect()
        }
        _ => par_eval(n / 2 + 1, |k| {
            f.response(2.0 * PI * k as f64 / n as f64).norm()
        }),
    }
}

/// `g(0) .. g(n - 1)` in order, in chunks on [`Permits`]
/// workers when there are enough points to pay for them.
fn par_eval(n: usize, g: impl Fn(usize) -> f64 + Sync) -> Vec<f64> {
    const CHUNK: usize = 1 << 11;
    let chunks = n.div_ceil(CHUNK);
    par_map(chunks, chunks > 1, |c| {
        (c * CHUNK..((c + 1) * CHUNK).min(n))
            .map(&g)
            .collect::<Vec<f64>>()
    })
    .concat()
}

/// Whether `t` runs at `ratio`: a power of two with one row per doubling.
pub fn check_ratio(
    t: &TunableCascade,
    ratio: audivane_protocol::RateRatio,
) -> Result<(), DesignError> {
    let Some(r) = ratio.as_integer() else {
        return Err(DesignError::Ratio {
            ratio,
            need: "an integer upsampling ratio",
        });
    };
    let Some(n) = audivane_protocol::design::tunable_stage_count(r) else {
        return Err(DesignError::Ratio {
            ratio,
            need: "a power-of-two ratio from x2 to x64",
        });
    };
    if t.stages.len() != n {
        return Err(DesignError::Field(FieldError {
            path: "design.stages".into(),
            message: format!(
                "x{r} takes {n} x2 stages, one per doubling; the list has {}",
                t.stages.len()
            ),
        }));
    }
    Ok(())
}

/// The callback work of `t` in `cx` (ratio already checked): each stage at
/// its own output rate ([`budget::Callback::Tunable`]). A Kaiser stage is
/// priced at its designed length (cached, [`stage`]); one that cannot be
/// designed at the length Kaiser's formula gives.
pub fn callback(t: &TunableCascade, cx: &BuildContext) -> budget::Callback {
    let mut stages = [budget::TunableCost::Fixed(CascadeStage::Fir); budget::TUNABLE_SLOTS];
    let fs = f64::from(cx.source_rate);
    for (i, row) in t.stages.iter().enumerate().take(budget::TUNABLE_SLOTS) {
        let rate = fs * (1u64 << i) as f64;
        stages[i] = match *row {
            TunableStage::Fixed { stage } => budget::TunableCost::Fixed(stage),
            TunableStage::Kaiser { stop_db, .. } => {
                let (pass, _) = pass_edge(row, rate);
                let taps = match stage(i, row, pass).as_deref() {
                    Ok(Stage {
                        filter: StageFilter::Fir(h),
                        ..
                    }) => h.len(),
                    _ => kaiser_taps(pass, stop_db + STOP_MARGIN_DB).min(KAISER_MAX_TAPS),
                };
                budget::TunableCost::Fir { taps }
            }
            TunableStage::Elliptic { order, .. } | TunableStage::InverseChebyshev { order, .. } => {
                budget::TunableCost::Sections {
                    sections: (order as usize).div_ceil(2),
                }
            }
        };
    }
    budget::Callback::Tunable {
        stages,
        count: t.stages.len().min(budget::TUNABLE_SLOTS),
    }
}

/// The design workspace of `t` at `ratio`: the stage scans, the clocked
/// impulse (each stage's input and output) and its spectrum, the common
/// grid, and the gate over the impulse.
pub fn workspace(t: &TunableCascade, ratio: usize) -> u64 {
    let n = t.stages.len();
    let span = (QUIET_FRAMES * ratio) as u64;
    let grid = 1u64 << (GRID_LOG2 as usize + n.max(1) - 1);
    let fft = span.next_power_of_two().max(grid);
    8 * 3 * span + 16 * fft + 8 * 8 * grid + budget::gate_workspace(span as usize, ratio, true)
}

/// The plan of `d` in `cx`: its fields and ratio checked, a list of
/// identical fixed rows planned as its preset. Designs nothing.
fn plan(d: &FilterDesign, t: &TunableCascade, cx: &BuildContext) -> Result<Plan, DesignError> {
    super::check::check(d).map_err(DesignError::Field)?;
    check_ratio(t, cx.ratio)?;
    if let Some(l) = legacy(t) {
        return super::feasibility_single(&l, cx);
    }
    let mut plan = Plan::runtime(d, cx);
    plan.workspace_bytes = plan.workspace_bytes.max(workspace(t, cx.ratio.up as usize));
    plan.check_workspace(cx)
}

/// [`super::feasibility`] of the tunable cascade `d` in `cx`: its fields,
/// its ratio and its plan, then gates 2 to 4 ([`designed`], cached by the
/// list and the source rate), so a config holds only lists that build. A
/// list of identical fixed rows is checked as its preset. Not cheap when
/// cold: off the real-time thread.
pub fn feasibility(
    d: &FilterDesign,
    t: &TunableCascade,
    cx: &BuildContext,
) -> Result<Plan, DesignError> {
    let plan = plan(d, t, cx)?;
    if legacy(t).is_none() {
        designed(t, cx.source_rate)?;
    }
    Ok(plan)
}

/// [`super::prepare`] of the tunable cascade `d` in `cx`: [`feasibility`],
/// then gates 2 to 4 ([`designed`]). A list of identical fixed rows
/// prepares as its preset.
pub fn prepare(
    d: &FilterDesign,
    t: &TunableCascade,
    cx: &BuildContext,
) -> Result<super::Prepared, DesignError> {
    let plan = plan(d, t, cx)?;
    let safety = match legacy(t) {
        Some(l) => super::prepare_single(&l, cx)?.safety,
        None => designed(t, cx.source_rate)?.safety,
    };
    Ok(super::Prepared {
        design: d.clone(),
        source_rate: cx.source_rate,
        ratio: cx.ratio,
        plan,
        kernel: None,
        bridge_taps: None,
        safety,
    })
}

#[cfg(test)]
mod tests;
