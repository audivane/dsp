//! Worker-side inference for native R45 through R48 tensor bundles.

mod context;
mod joint;
mod memory;
mod spectral;
mod timeline;
mod trunk;
mod weights;
pub(crate) use weights::{MAX_DIRECTORY, MAX_PAYLOAD, bundle_info};

use crate::model::{EngineInfo, Stage1Engine};
use crate::native::kernels::{self, Kernels};
use audivane_protocol::ipc::{StemsEngineKind, StemsLayout, StemsPrecision};
use memory::Memory;
use spectral::Spectral;
use trunk::Trunk;
use weights::{Config, Linear, Splitter, Weights};

/// Planar stereo hop at 44.1 kHz.
pub const HOP: usize = 128;
const LOOKAHEAD: usize = 7;
/// R48B uses seven future hops plus one synthesis hop.
pub const QUALITY_ALIGNMENT: usize = (LOOKAHEAD + 1) * HOP;

// Bounded by the typical number of completed hops in a 1024-frame block.
// Never wait for a full batch. Each hop retains its own spectrum until synthesis.
const BATCH: usize = crate::model::MAX_BATCH;
struct Frame {
    spectrum: Vec<realfft::num_complex::Complex32>,
    main: [f32; 32 * 19],
    onset: [f32; 32],
    low: [f32; 12 * 8],
    logits: Vec<f32>,
    presence: [f32; 6],
}

/// One stream. All scratch space, history and weights are owned by this instance.
pub struct TensorEngine {
    spectral: Spectral,
    trunk: Trunk,
    outputs: usize,
    direct: bool,
    alignment: usize,
    fold: Vec<f32>,
    frames: Vec<Frame>,
}

impl TensorEngine {
    /// Load a version 1 or version 2 JSON tensor directory and its paired little-endian payload.
    pub fn load(directory: &[u8], payload: &[u8]) -> Result<Self, String> {
        Self::with_kernels(
            directory,
            payload,
            kernels::best().unwrap_or(&kernels::SCALAR),
        )
    }

    /// Reference path for checking vectorized implementations.
    pub fn scalar(directory: &[u8], payload: &[u8]) -> Result<Self, String> {
        Self::with_kernels(directory, payload, &kernels::SCALAR)
    }

    fn with_kernels(directory: &[u8], payload: &[u8], k: &'static Kernels) -> Result<Self, String> {
        let (c, mut w) = Weights::parse(directory, payload)?;
        let outputs = c.outputs();
        let spectral = Spectral::new(&mut w, outputs)?;
        let trunk = Trunk::new(&mut w, c, k)?;
        w.finish()?;
        Ok(Self {
            spectral,
            trunk,
            outputs,
            direct: c.joint.is_some(),
            alignment: if c.lookahead() {
                QUALITY_ALIGNMENT
            } else {
                HOP
            },
            fold: if c.joint.is_some() {
                vec![0.; 6 * 2 * HOP]
            } else {
                Vec::new()
            },
            frames: (0..BATCH)
                .map(|_| Frame {
                    spectrum: vec![Default::default(); spectral::STEREO_BINS],
                    main: [0.; 32 * 19],
                    onset: [0.; 32],
                    low: [0.; 12 * 8],
                    presence: [0.; 6],
                    logits: vec![0.; outputs * 32 * 16],
                })
                .collect(),
        })
    }

    /// Delay in samples per channel from input to raw synthesis.
    pub fn alignment(&self) -> usize {
        self.alignment
    }

    /// Drums, bass, vocals and aggregate, or drums, bass, vocals, guitar, piano and Other.
    pub fn stems(&self) -> usize {
        self.outputs
    }
}

impl Stage1Engine for TensorEngine {
    fn step(&mut self, input: &[f32], out: &mut [f32]) -> Result<(), String> {
        if input.len() != 2 * HOP || out.len() != self.outputs * 2 * HOP {
            return Err(
                "native tensor engine requires one planar stereo hop per input and output".into(),
            );
        }
        self.step_batch(input, out)
    }

    fn configure_layout(&mut self, layout: StemsLayout) -> Result<(), String> {
        if self.direct {
            // R48 always computes all six waveforms, so changing the public
            // layout preserves the history of every mask and overlap.
            self.outputs = layout.stems().len();
        } else if layout == StemsLayout::Four && self.outputs == 6 {
            self.trunk.remove_splitter();
            self.spectral.keep_four();
            for frame in &mut self.frames {
                frame.logits.truncate(4 * 32 * 16);
            }
            self.outputs = 4;
        }
        if self.outputs != layout.stems().len() {
            return Err("this native bundle has no secondary masks".into());
        }
        Ok(())
    }

    fn max_batch(&self) -> usize {
        BATCH
    }

    fn step_batch(&mut self, input: &[f32], out: &mut [f32]) -> Result<(), String> {
        let n = input.len() / (2 * HOP);
        if !(1..=BATCH).contains(&n)
            || input.len() != n * 2 * HOP
            || out.len() != input.len() * self.outputs
        {
            return Err("invalid native batch dimensions".into());
        }
        if !input.iter().all(|x| x.is_finite()) {
            return Err("non-finite native input".into());
        }
        let frames = &mut self.frames[..n];
        for (x, frame) in input.as_chunks::<{ 2 * HOP }>().0.iter().zip(&mut *frames) {
            self.spectral
                .analyze(x, &mut frame.main, &mut frame.onset, &mut frame.low);
            self.spectral.swap_spectrum(&mut frame.spectrum);
        }
        self.trunk.run(frames);
        for (y, frame) in out.chunks_exact_mut(self.outputs * 2 * HOP).zip(frames) {
            self.spectral.swap_spectrum(&mut frame.spectrum);
            if !self.direct || self.outputs == 6 {
                self.spectral.synthesize(&frame.logits, y, self.direct);
            } else {
                self.spectral
                    .synthesize(&frame.logits, &mut self.fold, true);
                fold_four(&self.fold, y);
            }
        }
        if !out.iter().all(|x| x.is_finite()) {
            out.fill(0.);
            self.reset();
            return Err("non-finite native estimate".into());
        }
        Ok(())
    }
    fn reset(&mut self) {
        self.spectral.reset();
        self.trunk.reset();
    }
    fn threads(&self) -> usize {
        1
    }
    fn describe(&self) -> EngineInfo {
        EngineInfo {
            kind: StemsEngineKind::Native,
            precision: StemsPrecision::Full,
            threads: self.threads(),
        }
    }
}

fn fold_four(six: &[f32], four: &mut [f32]) {
    const N: usize = 2 * HOP;
    four[..3 * N].copy_from_slice(&six[..3 * N]);
    for (i, sample) in four[3 * N..].iter_mut().enumerate() {
        *sample = six[3 * N + i] + six[4 * N + i] + six[5 * N + i];
    }
}
