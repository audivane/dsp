//! Low-band history and spectral reads for the live analysis worker.

use super::span::Projection;
use super::{BINS_PER_OCTAVE, DB_FLOOR, F_MIN_HZ};
use crate::engine::spectrum::{HalfBandStage, LogBand, band_power, log_band, tonal_peaks};
use audivane_dsp_core::math::fft::RealFftPair;
use rustfft::num_complex::Complex64;
use std::sync::Arc;

/// Log bins narrower than this many window FFT bins read the low band's
/// long span (below about 1.6 kHz).
const CROSSOVER_BINS: f64 = 4.0;
/// The low band's rate: halved while it stays at or above this, so it lands
/// in 5..10 kHz (a rate under 10 kHz is kept).
const LOW_MIN_HZ: f64 = 5000.0;
/// The low band serves log bins up to this share of its rate (the last
/// half-band stage is flat there and its aliases fall above).
const LOW_PASS: f64 = 0.35;
/// The low band's span, s: its FFT is the power of two at or below it.
const LOW_SPAN_S: f64 = 0.75;

/// The mono sum's input and output decimated for the spectra's low band:
/// [`Binomial`] stages while the rate is high, then half-band stages (the
/// PEQ analyser's), and the newest span of pairs.
pub(super) struct LowBand {
    pre: Vec<Binomial>,
    stages: Vec<HalfBandStage>,
    hist: Vec<[f64; 2]>,
    pos: usize,
    filled: usize,
}

/// Stages at this input rate and above are [`Binomial`].
const BINOMIAL_FROM_HZ: f64 = 192_000.0;

/// A /2 decimator of (input, output) pairs with the kernel
/// `[1, 4, 6, 4, 1] / 16`, for the first stages, at
/// [`BINOMIAL_FROM_HZ`] and above, where the low band (under 3.5 kHz) is a
/// small share of the rate: what aliases into it is at least 99 dB down
/// and its droop there is under 0.01 dB in all, at a fraction of a
/// half-band's cost.
#[derive(Clone, Copy, Default)]
struct Binomial {
    /// The last four inputs, oldest first.
    h: [[f64; 2]; 4],
    odd: bool,
}

impl Binomial {
    #[inline]
    fn push(&mut self, v: [f64; 2]) -> Option<[f64; 2]> {
        let [a, b, c, d] = self.h;
        self.h = [b, c, d, v];
        self.odd = !self.odd;
        if self.odd {
            return None;
        }
        Some(std::array::from_fn(|i| {
            (a[i] + v[i] + 4.0 * (b[i] + d[i]) + 6.0 * c[i]) * (1.0 / 16.0)
        }))
    }
}

/// Halving stages to the low band's rate from `rate`.
fn low_stages(rate: u32) -> usize {
    let mut r = f64::from(rate);
    let mut s = 0;
    while r / 2.0 >= LOW_MIN_HZ {
        r /= 2.0;
        s += 1;
    }
    s
}

/// The low band's FFT length at its rate: the power of two at or below
/// [`LOW_SPAN_S`], at least 1024.
fn low_size(low_rate: f64) -> usize {
    let target = (low_rate * LOW_SPAN_S) as usize;
    let mut n = 1024;
    while n * 2 <= target {
        n *= 2;
    }
    n
}

impl LowBand {
    pub(super) fn new(rate: u32) -> Self {
        if rate == 0 {
            return Self {
                pre: Vec::new(),
                stages: Vec::new(),
                hist: Vec::new(),
                pos: 0,
                filled: 0,
            };
        }
        let k = low_stages(rate);
        let low = f64::from(rate) / f64::from(1u32 << k);
        let pre = (0..k)
            .take_while(|&s| f64::from(rate) / f64::from(1u32 << s) >= BINOMIAL_FROM_HZ)
            .count();
        let k = k - pre;
        Self {
            pre: vec![Binomial::default(); pre],
            stages: (0..k).map(|s| HalfBandStage::new(2, k - 1 - s)).collect(),
            hist: vec![[0.0; 2]; low_size(low)],
            pos: 0,
            filled: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.pre.fill(Binomial::default());
        for s in &mut self.stages {
            s.reset();
        }
        self.pos = 0;
        self.filled = 0;
    }

    /// One frame of the input `x` and output `y`.
    #[inline]
    pub(super) fn push(&mut self, x: f64, y: f64) {
        let n = self.hist.len();
        if n == 0 {
            return;
        }
        let mut v = [x, y];
        for s in &mut self.pre {
            match s.push(v) {
                Some(o) => v = o,
                None => return,
            }
        }
        for s in &mut self.stages {
            // Both channels step together: each has a sample out or neither.
            match (s.push(0, v[0]), s.push(1, v[1])) {
                (Some(a), Some(b)) => v = [a, b],
                _ => return,
            }
        }
        self.hist[self.pos] = v;
        self.pos = (self.pos + 1) % n;
        self.filled = (self.filled + 1).min(n);
    }

    /// The span, oldest first (input, output), once full.
    pub(super) fn window(&self) -> Option<(Vec<f64>, Vec<f64>)> {
        let n = self.hist.len();
        if n == 0 || self.filled < n {
            return None;
        }
        let (mut x, mut y) = (Vec::with_capacity(n), Vec::with_capacity(n));
        for i in 0..n {
            let [a, b] = self.hist[(self.pos + i) % n];
            x.push(a);
            y.push(b);
        }
        Some((x, y))
    }
}

/// A Hann-windowed FFT of one length: power per bin, a full-scale sine's
/// peak bin = 1.
struct Fft {
    fft: RealFftPair,
    window: Arc<[f64]>,
    buf: Vec<f64>,
    spec: Vec<Complex64>,
    /// `(Σ w / 2)²`: a full-scale sine's peak bin power.
    norm: f64,
}

impl Fft {
    fn new(n: usize) -> Self {
        let window: Arc<[f64]> = (0..n)
            .map(|i| 0.5 - 0.5 * (2.0 * std::f64::consts::PI * i as f64 / n as f64).cos())
            .collect();
        let half: f64 = window.iter().sum::<f64>() / 2.0;
        let fft = RealFftPair::new(n);
        let spec = vec![Complex64::new(0.0, 0.0); fft.spec_len()];
        Self {
            fft,
            buf: vec![0.0; n],
            window,
            spec,
            norm: half * half,
        }
    }

    fn power(&mut self, v: &[f64]) -> Vec<f64> {
        for ((b, &s), &w) in self.buf.iter_mut().zip(v).zip(self.window.iter()) {
            *b = s * w;
        }
        self.fft.forward_padded_complex(&self.buf, &mut self.spec);
        self.spec.iter().map(|c| c.norm_sqr() / self.norm).collect()
    }
}

/// Log bins at least this many FFT bins wide hold a sine's main lobe:
/// their band power reads its level, so no peak is searched for there.
const TONAL_BELOW_BINS: f64 = 16.0;

/// How one FFT resolution reads its log bins.
struct Reader {
    bin_hz: f64,
    /// FFT bins searched for sine peaks (those of the bins narrower than
    /// [`TONAL_BELOW_BINS`], and a margin for the search's wings).
    tonal_bins: usize,
    bands: Vec<LogBand>,
    /// Log-grid index -> entry of `bands`.
    slot_of: Vec<Option<usize>>,
}

impl Reader {
    /// The log bins of a `count`-bin grid that `keep(lo, hi)` accepts, from
    /// an FFT of `bin_hz` per bin and `max_bin` the last, edges clamped to
    /// `nyq`.
    fn new(
        count: usize,
        bin_hz: f64,
        max_bin: usize,
        nyq: f64,
        keep: impl Fn(f64, f64) -> bool,
    ) -> Self {
        let half = 2f64.powf(0.5 / f64::from(BINS_PER_OCTAVE));
        let mut bands = Vec::new();
        let mut slot_of = vec![None; count];
        let mut tonal_bins = 0;
        for (index, slot) in slot_of.iter_mut().enumerate() {
            let c = F_MIN_HZ * 2f64.powf(index as f64 / f64::from(BINS_PER_OCTAVE));
            let (lo, hi) = (c / half, (c * half).min(nyq));
            if !keep(lo, hi) {
                continue;
            }
            *slot = Some(bands.len());
            if hi - lo < TONAL_BELOW_BINS * bin_hz {
                tonal_bins = ((hi / bin_hz).ceil() as usize + 10).min(max_bin + 1);
            }
            bands.push(log_band(index, lo, hi, bin_hz, max_bin));
        }
        Self {
            bin_hz,
            tonal_bins,
            bands,
            slot_of,
        }
    }

    /// Per log bin it serves, into `out` (linear power): the interpolated
    /// band power, or a sine's peak level where the bin holds one, whichever
    /// is higher.
    fn read(&self, p: &[f64], out: &mut [f64]) {
        let mut tonal = vec![0.0; self.bands.len()];
        let searched = &p[..self.tonal_bins.min(p.len())];
        tonal_peaks(searched, self.bin_hz, &self.slot_of, &mut tonal);
        for (band, t) in self.bands.iter().zip(tonal) {
            out[band.index] = band_power(p, band).max(t);
        }
    }
}

/// The FFTs and the log grid for one window size and rate.
pub(super) struct Spectral {
    rate: u32,
    short: Fft,
    short_bins: Reader,
    /// The low band's FFT and the log bins it serves (none at very low
    /// rates).
    long: Fft,
    long_bins: Reader,
    count: usize,
}

impl Spectral {
    pub(super) fn new(n: usize, rate: u32) -> Self {
        let short = Fft::new(n);
        let df = f64::from(rate) / n as f64;
        let nyq = f64::from(rate) / 2.0;
        let count = if nyq > F_MIN_HZ {
            (f64::from(BINS_PER_OCTAVE) * (nyq / F_MIN_HZ).log2()).floor() as usize + 1
        } else {
            1
        };
        let short_bins = Reader::new(count, df, n / 2, nyq, |_, _| true);
        let k = low_stages(rate);
        let low_rate = f64::from(rate) / f64::from(1u32 << k);
        let ln = low_size(low_rate);
        let long_bins = Reader::new(count, low_rate / ln as f64, ln / 2, nyq, |lo, hi| {
            hi - lo < CROSSOVER_BINS * df && hi <= LOW_PASS * low_rate
        });
        Self {
            rate,
            short,
            short_bins,
            long: Fft::new(ln),
            long_bins,
            count,
        }
    }

    pub(super) fn window(&self) -> Arc<[f64]> {
        Arc::clone(&self.short.window)
    }

    /// Power per window FFT bin of `v` windowed, a full-scale sine's peak
    /// bin = 1.
    pub(super) fn power(&mut self, v: &[f64]) -> Vec<f64> {
        self.short.power(v)
    }

    /// The low band's power spectra of the music and of the added content
    /// `a = y − g x` (`g` fitted over the span; `g0`, the window's, when the
    /// span has no music, or `fixed`), its DC out.
    pub(super) fn long_powers(
        &mut self,
        x: &[f64],
        y: &[f64],
        g0: f64,
        fixed: bool,
    ) -> Option<(Vec<f64>, Vec<f64>)> {
        if self.long_bins.bands.is_empty() || x.len() != self.long.buf.len() {
            return None;
        }
        let w = Arc::clone(&self.long.window);
        let g = match Projection::new(&w, x).of(y) {
            Some(g) if !fixed => g,
            _ => g0,
        };
        let mut a: Vec<f64> = x.iter().zip(y).map(|(x, y)| y - g * x).collect();
        let sw: f64 = w.iter().sum();
        let dc = a.iter().zip(w.iter()).map(|(a, w)| a * w).sum::<f64>() / sw;
        for v in &mut a {
            *v -= dc;
        }
        Some((self.long.power(x), self.long.power(&a)))
    }

    /// Linear power per log bin: the window's FFT for every bin, the long
    /// span's (`long`) for the low band.
    fn read(&self, p: &[f64], long: Option<&[f64]>) -> Vec<f64> {
        let mut out = vec![0.0; self.count];
        self.short_bins.read(p, &mut out);
        if let Some(l) = long {
            self.long_bins.read(l, &mut out);
        }
        out
    }

    /// Linear power read by each resolution independently, for tests.
    #[cfg(test)]
    pub(super) fn probe(
        &self,
        music: &[f64],
        added: &[f64],
        music_long: Option<&[f64]>,
        added_long: Option<&[f64]>,
    ) -> [Vec<f64>; 4] {
        let long_only = |p: Option<&[f64]>| {
            let mut out = vec![0.0; self.count];
            if let Some(p) = p {
                self.long_bins.read(p, &mut out);
            }
            out
        };
        [
            self.read(music, None),
            self.read(added, None),
            long_only(music_long),
            long_only(added_long),
        ]
    }

    /// Per log bin, dB to 0.1.
    pub(super) fn bins(&self, p: &[f64], long: Option<&[f64]>) -> Vec<f32> {
        self.read(p, long).into_iter().map(bin_db).collect()
    }

    /// Power-weighted mean frequency of `p` from 20 Hz to 20 kHz.
    pub(super) fn centroid(&self, p: &[f64]) -> f64 {
        let df = f64::from(self.rate) / self.short.buf.len() as f64;
        let (mut num, mut den) = (0.0, 0.0);
        for (k, &v) in p.iter().enumerate() {
            let f = k as f64 * df;
            if (20.0..=20_000.0).contains(&f) {
                num += f * v;
                den += v;
            }
        }
        if den > 0.0 { num / den } else { 0.0 }
    }
}

/// Linear power to dB, rounded to 0.1 (the floor below it).
fn bin_db(v: f64) -> f32 {
    let d = if v > 0.0 {
        (10.0 * v.log10()).max(DB_FLOOR)
    } else {
        DB_FLOOR
    };
    ((d * 10.0).round() / 10.0) as f32
}
