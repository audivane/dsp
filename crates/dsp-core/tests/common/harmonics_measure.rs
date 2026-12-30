//! Shared tone measurement for the harmonics circuit tests: drive a
//! stage with a settled tone and read the harmonic magnitudes back.

use audivane_dsp_core::harmonics::Harmonics;
use audivane_protocol::HarmonicsConfig;
use std::f64::consts::TAU;

pub(crate) use super::signal::db;

/// `amp cos(w t)` with a 30 ms fade-in: `settle` s then 0.25 s (whole
/// cycles for multiples of 4 Hz).
#[allow(dead_code)]
pub(crate) fn tone(rate: f64, f: f64, amp: f64, settle: f64) -> (Vec<f64>, usize) {
    let ns = (settle * rate) as usize;
    let nw = (0.25 * rate) as usize;
    let fade = (0.03 * rate) as usize;
    let w = TAU * f / rate;
    let x = (0..ns + nw)
        .map(|s| {
            let g = if s < fade {
                0.5 - 0.5 * (std::f64::consts::PI * s as f64 / fade as f64).cos()
            } else {
                1.0
            };
            g * amp * (w * s as f64).cos()
        })
        .collect();
    (x, ns)
}

/// Magnitude of `y[from..]` at `f`.
#[allow(dead_code)]
pub(crate) fn mag(y: &[f64], from: usize, rate: f64, f: f64) -> f64 {
    let seg = &y[from..];
    let w = TAU * f / rate;
    let (mut re, mut im) = (0.0, 0.0);
    for (i, &s) in seg.iter().enumerate() {
        let ph = w * (i + from) as f64;
        re += s * ph.cos();
        im += s * ph.sin();
    }
    2.0 * re.hypot(im) / seg.len() as f64
}

#[allow(dead_code)]
pub(crate) struct Tone {
    pub(crate) h: Vec<f64>,
    pub(crate) amp: f64,
}

impl Tone {
    #[allow(dead_code)]
    pub(crate) fn dbc(&self, k: usize) -> f64 {
        db(self.h[k] / self.h[1])
    }
    #[allow(dead_code)]
    pub(crate) fn thd(&self) -> f64 {
        let p: f64 = self.h[2..].iter().map(|x| x * x).sum();
        10.0 * (p / (self.h[1] * self.h[1])).max(1e-24).log10()
    }
    #[allow(dead_code)]
    pub(crate) fn gain(&self) -> f64 {
        db(self.h[1] / self.amp)
    }
}

#[allow(dead_code)]
pub(crate) fn measure(
    cfg: &HarmonicsConfig,
    rate: f64,
    f: f64,
    dbfs: f64,
    settle: f64,
    run: fn(&mut Harmonics, &[f64]) -> Vec<f64>,
) -> Tone {
    let mut st = Harmonics::try_new(cfg, rate, 1).expect("stage");
    measure_stage(&mut st, rate, f, dbfs, settle, run)
}

#[allow(dead_code)]
pub(crate) fn measure_stage(
    st: &mut Harmonics,
    rate: f64,
    f: f64,
    dbfs: f64,
    settle: f64,
    run: fn(&mut Harmonics, &[f64]) -> Vec<f64>,
) -> Tone {
    let amp = 10f64.powf(dbfs / 20.0);
    let (x, from) = tone(rate, f, amp, settle);
    let y = run(st, &x);
    let h = (0..=9)
        .map(|k| {
            if (k as f64) * f < 0.5 * rate {
                mag(&y, from, rate, k as f64 * f)
            } else {
                0.0
            }
        })
        .collect();
    Tone { h, amp }
}

#[allow(dead_code)]
pub(crate) fn par<T: Send>(n: usize, f: impl Fn(usize) -> T + Sync) -> Vec<T> {
    std::thread::scope(|s| {
        let hs: Vec<_> = (0..n)
            .map(|i| {
                s.spawn({
                    let f = &f;
                    move || f(i)
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).collect()
    })
}
