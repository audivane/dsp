//! Rolling regression and weighted fits for the live analysis worker.

use super::{AVERAGE_S, fft_size};
use std::collections::VecDeque;

/// Segments of the window for the peak of the added level.
const PEAK_SEGMENTS: usize = 8;

/// The fit of `g` behind the headline: the mono sum's input `x` and output
/// `y` of every frame as sums per segment (1/8 of a window: the peak's
/// grain) in groups of eight (a window's length: the grain of the DC and of
/// the music's level), the newest [`AVERAGE_S`] of them. The added content
/// is `a = y − g x` with one fit of `g` over the whole span, so music whose
/// power sits in the bass (most music; pink noise) gives it many
/// independent stretches: a window's own fit has a few, and the added
/// content that happens to correlate with the music in them (H2 raises the
/// treble's gain on the bass wave's crests) goes into `g`, reading the
/// added level low (0.4 to 1.1 dB on noise-like music). The level changes
/// that are no added content follow the span: `g` per segment is
/// `β₀ + β₁ ℓ + β₂ d`, `ℓ` the music's power over the group (the curve's own
/// compression on loud passages) and `d` the sag's drive gain from the tap
/// (sag's turn-down), each left out while it does not change. Faster gain
/// changes (sag's attack, the envelope's ripple) stay in `a` as the
/// sidebands they make, as in a window.
pub(super) struct SpanFit {
    seg_len: usize,
    /// Complete groups fitted.
    groups: usize,
    cur: Seg,
    /// Complete segments, oldest first, from a group's start.
    segs: VecDeque<Seg>,
    /// Segments completed since the reset.
    done: u64,
    /// Frames pushed since the reset.
    pushed: u64,
}

/// One segment's sums: frames, `Σx`, `Σy`, `Σx²`, `Σxy`, `Σy²`, the sag's
/// drive gain summed per frame, and where it ends (frames pushed).
#[derive(Clone, Copy, Default)]
struct Seg {
    n: f64,
    sx: f64,
    sy: f64,
    sxx: f64,
    sxy: f64,
    syy: f64,
    sag: f64,
    end: u64,
}

/// One segment as the fit reads it: where it starts and ends (frames
/// pushed), the added content's power around its group's DC, the music
/// out's (`g² Σx²`) and in's (`Σx²`).
#[derive(Clone, Copy)]
pub(super) struct SegRead {
    start: u64,
    end: u64,
    added: f64,
    music: f64,
    sxx: f64,
}

/// A stretch as the span's fit reads it: the added content's power, the
/// music out's and in's, and the loudest segment's power ratio.
#[derive(Clone, Copy)]
pub(super) struct SpanRead {
    pub(super) added: f64,
    pub(super) music: f64,
    pub(super) sxx: f64,
    pub(super) peak: f64,
}

/// The segments within `start..end` (frames pushed) as the span's fit
/// reads them (`None`: none); segments with under 1/1000 of their mean
/// music power have no peak, as in [`peak_ratio`].
pub(super) fn span_read(start: u64, end: u64, segs: &[SegRead]) -> Option<SpanRead> {
    let inside = || segs.iter().filter(|s| s.start >= start && s.end <= end);
    let count = inside().count();
    if count == 0 {
        return None;
    }
    let (mut added, mut music, mut sxx) = (0.0, 0.0, 0.0);
    for s in inside() {
        added += s.added;
        music += s.music;
        sxx += s.sxx;
    }
    let floor = 1e-3 * sxx / count as f64;
    let peak = inside()
        .filter(|s| s.sxx > floor && s.music > 0.0)
        .fold(0.0_f64, |b, s| b.max(s.added / s.music));
    Some(SpanRead {
        added,
        music,
        sxx,
        peak,
    })
}

impl SpanFit {
    /// Frames pushed since the reset.
    pub(super) fn pushed(&self) -> u64 {
        self.pushed
    }

    pub(super) fn new(rate: u32) -> Self {
        let n = if rate == 0 { 0 } else { fft_size(rate) };
        let groups = if n == 0 {
            0
        } else {
            ((AVERAGE_S * f64::from(rate) / n as f64) as usize).max(1)
        };
        Self {
            seg_len: n / PEAK_SEGMENTS,
            groups,
            cur: Seg::default(),
            segs: VecDeque::with_capacity((groups + 1) * PEAK_SEGMENTS),
            done: 0,
            pushed: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.cur = Seg::default();
        self.segs.clear();
        self.done = 0;
        self.pushed = 0;
    }

    #[inline]
    pub(super) fn push(&mut self, x: f64, y: f64, sag: f64) {
        if self.seg_len == 0 {
            return;
        }
        self.pushed += 1;
        let c = &mut self.cur;
        c.n += 1.0;
        c.sx += x;
        c.sy += y;
        c.sxx += x * x;
        c.sxy += x * y;
        c.syy += y * y;
        c.sag += sag;
        if c.n as usize >= self.seg_len {
            c.end = self.pushed;
            self.segs.push_back(std::mem::take(c));
            self.done += 1;
            if self.segs.len() > (self.groups + 1) * PEAK_SEGMENTS {
                self.segs.drain(..PEAK_SEGMENTS);
            }
        }
    }

    /// Fit `g` over the newest complete groups and read every segment
    /// from the oldest of them on (when `fixed`, tests only: `g` is `g0`,
    /// the stage's linear part, which the sag leaves as it is); `None`
    /// before the first group.
    pub(super) fn fit(&self, g0: f64, fixed: bool) -> Option<Vec<SegRead>> {
        let partial = (self.done % PEAK_SEGMENTS as u64) as usize;
        let usable = self.segs.len().checked_sub(partial)?;
        let ng = (usable / PEAK_SEGMENTS).min(self.groups);
        if ng == 0 {
            return None;
        }
        let segs: Vec<Seg> = self
            .segs
            .range(usable - ng * PEAK_SEGMENTS..)
            .copied()
            .collect();
        let fitted = ng * PEAK_SEGMENTS;
        // The last group may be partial: read, not fitted.
        let groups: Vec<&[Seg]> = segs.chunks(PEAK_SEGMENTS).collect();
        // The regressors, each relative to its mean over the fitted span:
        // the group's music power and the segment's drive gain.
        let power: Vec<f64> = groups
            .iter()
            .map(|g| {
                let (n, sx, sxx) = g.iter().fold((0.0, 0.0, 0.0), |(n, a, b), s| {
                    (n + s.n, a + s.sx, b + s.sxx)
                });
                (sxx / n - (sx / n).powi(2)).max(0.0)
            })
            .collect();
        let mean_power = power[..ng].iter().sum::<f64>() / ng as f64;
        let drive: Vec<f64> = segs.iter().map(|s| s.sag / s.n).collect();
        let mean_drive = drive[..fitted].iter().sum::<f64>() / fitted as f64;
        let rel = |v: f64, mean: f64| if mean > 0.0 { v / mean - 1.0 } else { 0.0 };
        let level: Vec<f64> = power.iter().map(|&p| rel(p, mean_power)).collect();
        let sag: Vec<f64> = drive.iter().map(|&d| rel(d, mean_drive)).collect();
        let mut use_level = level[..ng].iter().any(|v| v.abs() > 1e-3);
        let mut use_sag = sag[..fitted].iter().any(|v| v.abs() > 1e-6);
        let regs = |si: usize, use_level: bool, use_sag: bool| -> [f64; 3] {
            [
                1.0,
                if use_level {
                    level[si / PEAK_SEGMENTS]
                } else {
                    0.0
                },
                if use_sag { sag[si] } else { 0.0 },
            ]
        };
        // Least squares over the fitted groups, each around its own DC.
        let beta = loop {
            if fixed {
                break [0.0; 3];
            }
            let mut a = [[0.0; 3]; 3];
            let mut b = [0.0; 3];
            for (gi, g) in groups[..ng].iter().enumerate() {
                let (mut u, mut n, mut sy) = ([0.0; 3], 0.0, 0.0);
                for (j, s) in g.iter().enumerate() {
                    let r = regs(gi * PEAK_SEGMENTS + j, use_level, use_sag);
                    for p in 0..3 {
                        u[p] += r[p] * s.sx;
                        b[p] += r[p] * s.sxy;
                        for q in 0..3 {
                            a[p][q] += r[p] * r[q] * s.sxx;
                        }
                    }
                    n += s.n;
                    sy += s.sy;
                }
                for p in 0..3 {
                    b[p] -= u[p] * sy / n;
                    for q in 0..3 {
                        a[p][q] -= u[p] * u[q] / n;
                    }
                }
            }
            // A regressor left out: an identity row.
            for (p, on) in [(1, use_level), (2, use_sag)] {
                if !on {
                    a[p] = [0.0; 3];
                    a[p][p] = 1.0;
                    b[p] = 0.0;
                }
            }
            match solve3(a, b) {
                Some(beta) => break beta,
                None if use_level || use_sag => (use_level, use_sag) = (false, false),
                None => return None,
            }
        };
        let gain = |si: usize| -> f64 {
            if fixed {
                // The rail compresses the curve, never the linear gain.
                return g0;
            }
            let r = regs(si, use_level, use_sag);
            beta[0] * r[0] + beta[1] * r[1] + beta[2] * r[2]
        };
        let mut out = Vec::with_capacity(segs.len());
        for (gi, g) in groups.iter().enumerate() {
            let at = gi * PEAK_SEGMENTS;
            let (mut n, mut sa) = (0.0, 0.0);
            for (j, s) in g.iter().enumerate() {
                n += s.n;
                sa += s.sy - gain(at + j) * s.sx;
            }
            // The group's DC.
            let m = sa / n;
            for (j, s) in g.iter().enumerate() {
                let k = gain(at + j);
                let added = s.syy - 2.0 * k * s.sxy + k * k * s.sxx - 2.0 * m * (s.sy - k * s.sx)
                    + s.n * m * m;
                out.push(SegRead {
                    start: s.end - s.n as u64,
                    end: s.end,
                    added: added.max(0.0),
                    music: k * k * s.sxx,
                    sxx: s.sxx,
                });
            }
        }
        Some(out)
    }
}

/// `a β = b` for a 3×3 system (partial pivoting); `None` when singular.
fn solve3(mut a: [[f64; 3]; 3], mut b: [f64; 3]) -> Option<[f64; 3]> {
    let scale = a
        .iter()
        .map(|r| r.iter().fold(0.0_f64, |m, v| m.max(v.abs())))
        .fold(0.0_f64, f64::max);
    if scale <= 0.0 {
        return None;
    }
    for c in 0..3 {
        let p = (c..3).max_by(|&i, &j| a[i][c].abs().total_cmp(&a[j][c].abs()))?;
        if a[p][c].abs() <= 1e-12 * scale {
            return None;
        }
        a.swap(c, p);
        b.swap(c, p);
        for r in c + 1..3 {
            let f = a[r][c] / a[c][c];
            for k in c..3 {
                a[r][k] -= f * a[c][k];
            }
            b[r] -= f * b[c];
        }
    }
    let mut x = [0.0; 3];
    for c in (0..3).rev() {
        let s: f64 = (c + 1..3).map(|k| a[c][k] * x[k]).sum();
        x[c] = (b[c] - s) / a[c][c];
    }
    Some(x)
}

/// The least-squares coefficient of the music `x` in a signal over a Hann
/// window, both with their DC out.
pub(super) struct Projection<'a> {
    w: &'a [f64],
    x: &'a [f64],
    /// The music's weighted mean and `Σ w (x − mean)²`.
    mx: f64,
    sxx: f64,
}

impl<'a> Projection<'a> {
    pub(super) fn new(w: &'a [f64], x: &'a [f64]) -> Self {
        let (mut sw, mut s1, mut s2) = (0.0, 0.0, 0.0);
        for (w, x) in w.iter().zip(x) {
            sw += w;
            s1 += w * x;
            s2 += w * x * x;
        }
        let mx = if sw > 0.0 { s1 / sw } else { 0.0 };
        Self {
            w,
            x,
            mx,
            sxx: s2 - sw * mx * mx,
        }
    }

    /// The coefficient of the music in `v` (`None`: no music to fit on).
    pub(super) fn of(&self, v: &[f64]) -> Option<f64> {
        if self.sxx <= 1e-30 {
            return None;
        }
        let (mut sv, mut sxv) = (0.0, 0.0);
        for ((w, x), v) in self.w.iter().zip(self.x).zip(v) {
            sv += w * v;
            sxv += w * x * v;
        }
        Some((sxv - self.mx * sv) / self.sxx)
    }
}

/// The loudest of [`PEAK_SEGMENTS`] segments of `part` against the music
/// out there (`g x`), a power ratio; segments where the music is under
/// 1/1000 of its mean power are skipped.
pub(super) fn peak_ratio(x: &[f64], part: &[f64], g: f64) -> f64 {
    let n = x.len();
    let seg = (n / PEAK_SEGMENTS).max(1);
    let mean: f64 = x.iter().map(|v| v * v).sum::<f64>() / PEAK_SEGMENTS as f64;
    let mut best = 0.0_f64;
    for s in 0..PEAK_SEGMENTS {
        let r = s * seg..((s + 1) * seg).min(n);
        let mx: f64 = x[r.clone()].iter().map(|v| v * v).sum();
        if mx <= 1e-3 * mean || mx <= 0.0 || g == 0.0 {
            continue;
        }
        let mp: f64 = part[r].iter().map(|v| v * v).sum();
        best = best.max(mp / (g * g * mx));
    }
    best
}
