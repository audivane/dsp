//! The six-stem partition (stage 2): a causal STFT split of one
//! first-stage stem by a `mag → masks` graph, in Rust.
//!
//! Every [`PART_HOP`] frames, the newest [`PART_FFT`] frames of the input
//! stem (left history starts at zero) are windowed with a periodic
//! square-root Hann window and transformed (unnormalized forward FFT). The
//! graph takes the channel-mean magnitude `sqrt(mean_c |X_c|²)` and its
//! state and returns three masks per bin (two stems and the remainder,
//! stereo-linked). The two stems' spectra (mask times the complex
//! spectrum) are transformed back (normalized inverse), windowed again and
//! overlap-added; the oldest [`PART_HOP`] frames are then complete and
//! scaled by 0.5 (the squared window overlap-adds to 2). Every stream is
//! delayed by [`PART_DELAY`] to match, and the remainder is the delayed
//! input stem minus the two. The stems still sum to the delayed input.
//! This follows the Round 5 reference player exactly.

use crate::backend::{StemBackend, TractGraph};
use crate::manifest::{PART_BINS, PART_DELAY, PART_FFT, PART_HOP, PART_MASKS, Stage2};
use crate::model::CheckedGraph;
use realfft::num_complex::Complex;
use realfft::{ComplexToReal, RealFftPlanner, RealToComplex};
use std::sync::Arc;

pub struct Partition {
    graph: Box<dyn StemBackend>,
    h: Vec<f32>,
    /// First-stage stems and the one split.
    k1: usize,
    input: usize,
    window: Vec<f64>,
    fwd: Arc<dyn RealToComplex<f64>>,
    inv: Arc<dyn ComplexToReal<f64>>,
    /// `[stem][ch][PART_DELAY + PART_HOP]`: history then the block.
    ext: Vec<f64>,
    /// Frames of the current block filled.
    filled: usize,
    /// `[2 stems][2 ch][PART_FFT]` overlap-add.
    ola: Vec<f64>,
    time: Vec<f64>,
    spec: [Vec<Complex<f64>>; 2],
    work: Vec<Complex<f64>>,
    scratch_f: Vec<Complex<f64>>,
    scratch_i: Vec<Complex<f64>>,
}

const EXT: usize = PART_DELAY + PART_HOP;

impl Partition {
    pub fn build(
        g: &CheckedGraph,
        p: &Stage2,
        k1: usize,
        input: usize,
        hop: usize,
    ) -> Result<Partition, String> {
        if !PART_HOP.is_multiple_of(hop) {
            return Err(format!("first-stage hop {hop} does not divide {PART_HOP}"));
        }
        let graph = TractGraph::build(
            &g.proto,
            &g.info,
            &["mag", "h"],
            &["masks", "next_h"],
            &g.file,
        )?;
        let mut planner = RealFftPlanner::<f64>::new();
        let fwd = planner.plan_fft_forward(PART_FFT);
        let inv = planner.plan_fft_inverse(PART_FFT);
        let window = (0..PART_FFT)
            .map(|n| {
                (0.5 - 0.5 * (std::f64::consts::TAU * n as f64 / PART_FFT as f64).cos()).sqrt()
            })
            .collect();
        let scratch_f = fwd.make_scratch_vec();
        let scratch_i = inv.make_scratch_vec();
        Ok(Partition {
            graph: Box::new(graph),
            h: vec![0.0; p.state_shape.iter().product()],
            k1,
            input,
            window,
            ext: vec![0.0; k1 * 2 * EXT],
            filled: 0,
            ola: vec![0.0; 2 * 2 * PART_FFT],
            time: vec![0.0; PART_FFT],
            spec: [fwd.make_output_vec(), fwd.make_output_vec()],
            work: fwd.make_output_vec(),
            fwd,
            inv,
            scratch_f,
            scratch_i,
        })
    }

    /// Stems per output frame.
    pub fn stems(&self) -> usize {
        self.k1 + PART_MASKS - 1
    }

    pub fn reset(&mut self) {
        self.h.fill(0.0);
        self.ext.fill(0.0);
        self.ola.fill(0.0);
        self.filled = 0;
    }

    /// First-stage frames in (`[frame][k1][ch]`); whole blocks out
    /// (`[frame][stems][ch]`, delayed by [`PART_DELAY`]).
    pub fn push(&mut self, frames: &[f32]) -> Result<Vec<f32>, String> {
        let k1 = self.k1;
        let n = frames.len() / (k1 * 2);
        let stride_out = self.stems() * 2;
        let mut out = Vec::with_capacity((n + PART_HOP) / PART_HOP * PART_HOP * stride_out);
        let mut i = 0;
        while i < n {
            let take = (PART_HOP - self.filled).min(n - i);
            for t in 0..take {
                for k in 0..k1 {
                    for c in 0..2 {
                        self.ext[(k * 2 + c) * EXT + PART_DELAY + self.filled + t] =
                            f64::from(frames[((i + t) * k1 + k) * 2 + c]);
                    }
                }
            }
            self.filled += take;
            i += take;
            if self.filled == PART_HOP {
                self.filled = 0;
                self.block(&mut out)?;
            }
        }
        Ok(out)
    }

    fn block(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
        let inp = self.input;
        // Analysis: the newest PART_FFT frames of the input stem.
        for c in 0..2 {
            let src = &self.ext[(inp * 2 + c) * EXT..(inp * 2 + c + 1) * EXT];
            for (t, w) in self
                .time
                .iter_mut()
                .zip(src[EXT - PART_FFT..].iter().zip(&self.window))
            {
                *t = w.0 * w.1;
            }
            self.fwd
                .process_with_scratch(&mut self.time, &mut self.spec[c], &mut self.scratch_f)
                .map_err(|e| format!("partition transform: {e}"))?;
        }
        let mag: Vec<f32> = (0..PART_BINS)
            .map(|b| {
                (0.5 * (self.spec[0][b].norm_sqr() + self.spec[1][b].norm_sqr())).sqrt() as f32
            })
            .collect();
        let mut outs = self.graph.run(&[&mag, &self.h])?;
        let next_h = outs.pop().ok_or("partition: no state")?;
        let masks = outs.pop().ok_or("partition: no masks")?;
        if next_h.len() != self.h.len()
            || masks.len() != PART_MASKS * PART_BINS
            || !next_h.iter().chain(&masks).all(|v| v.is_finite())
        {
            return Err("partition: invalid masks or state".into());
        }
        self.h = next_h;
        // Synthesis of the two split stems.
        for j in 0..PART_MASKS - 1 {
            for c in 0..2 {
                for b in 0..PART_BINS {
                    self.work[b] = self.spec[c][b] * f64::from(masks[j * PART_BINS + b]);
                }
                // A real signal's DC and Nyquist bins are real.
                self.work[0].im = 0.0;
                self.work[PART_BINS - 1].im = 0.0;
                self.inv
                    .process_with_scratch(&mut self.work, &mut self.time, &mut self.scratch_i)
                    .map_err(|e| format!("partition inverse: {e}"))?;
                let ola = &mut self.ola[(j * 2 + c) * PART_FFT..(j * 2 + c + 1) * PART_FFT];
                let norm = 1.0 / PART_FFT as f64;
                for ((o, t), w) in ola.iter_mut().zip(&self.time).zip(&self.window) {
                    *o += t * norm * w;
                }
            }
        }
        // Output the oldest PART_HOP frames.
        let k1 = self.k1;
        for t in 0..PART_HOP {
            for k in 0..k1 {
                if k == inp {
                    continue;
                }
                for c in 0..2 {
                    out.push(self.ext[(k * 2 + c) * EXT + t] as f32);
                }
            }
            let mut split = [[0.0f64; 2]; PART_MASKS - 1];
            for (j, s) in split.iter_mut().enumerate() {
                for c in 0..2 {
                    s[c] = self.ola[(j * 2 + c) * PART_FFT + t] * 0.5;
                    out.push(s[c] as f32);
                }
            }
            for c in 0..2 {
                let mut rem = self.ext[(inp * 2 + c) * EXT + t];
                for s in &split {
                    rem -= s[c];
                }
                out.push(rem as f32);
            }
        }
        for row in self.ola.chunks_mut(PART_FFT) {
            row.copy_within(PART_HOP.., 0);
            row[PART_FFT - PART_HOP..].fill(0.0);
        }
        for row in self.ext.chunks_mut(EXT) {
            row.copy_within(PART_HOP.., 0);
        }
        Ok(())
    }
}
