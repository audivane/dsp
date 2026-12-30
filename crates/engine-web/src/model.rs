//! The tensor-only subset of the desktop model host used by the shared pipeline.

use crate::tensor::{HOP, TensorEngine};
use audivane_protocol::ipc::{StemsEngineKind, StemsLayout, StemsPrecision};

pub const MAX_BATCH: usize = 8;
const WIDTH: usize = 6 * 2;

#[allow(dead_code)]
pub struct EngineInfo {
    pub kind: StemsEngineKind,
    pub precision: StemsPrecision,
    pub threads: usize,
}

#[allow(dead_code)]
pub trait Stage1Engine {
    fn step(&mut self, input: &[f32], out: &mut [f32]) -> Result<(), String>;
    fn configure_layout(&mut self, layout: StemsLayout) -> Result<(), String>;
    fn max_batch(&self) -> usize;
    fn step_batch(&mut self, input: &[f32], out: &mut [f32]) -> Result<(), String>;
    fn reset(&mut self);
    fn threads(&self) -> usize;
    fn describe(&self) -> EngineInfo;
}

pub struct Separator {
    net: TensorEngine,
    skip: usize,
    pending: Vec<f32>,
    planar: Vec<f32>,
    estimates: Vec<f32>,
    ready: Vec<f32>,
}

impl Separator {
    pub fn new(net: TensorEngine) -> Self {
        let frames = net.max_batch() * HOP;
        Self {
            skip: net.alignment(),
            net,
            pending: Vec::new(),
            planar: vec![0.; frames * 2],
            estimates: vec![0.; frames * WIDTH],
            ready: Vec::new(),
        }
    }

    pub fn stems(&self) -> usize {
        self.net.stems()
    }

    pub fn alignment(&self) -> usize {
        self.net.alignment()
    }

    pub fn granularity(&self) -> usize {
        HOP
    }

    pub fn reset(&mut self) {
        self.net.reset();
        self.skip = self.net.alignment();
        self.pending.clear();
        self.ready.clear();
    }

    pub fn push(&mut self, frames: &[f32]) -> Result<(), String> {
        self.pending.extend_from_slice(frames);
        let complete = self.pending.len() / (2 * HOP) * (2 * HOP);
        for batch in self.pending[..complete].chunks(self.planar.len()) {
            // Each stereo hop is planar inside a batch.
            let input = &mut self.planar[..batch.len()];
            for (hop, dst) in batch
                .as_chunks::<{ 2 * HOP }>()
                .0
                .iter()
                .zip(input.as_chunks_mut::<{ 2 * HOP }>().0)
            {
                for (i, pair) in hop.as_chunks::<2>().0.iter().enumerate() {
                    dst[i] = pair[0];
                    dst[i + HOP] = pair[1];
                }
            }
            let output = &mut self.estimates[..batch.len() / 2 * WIDTH];
            self.net.step_batch(input, output)?;
            // Match the desktop worker's runaway estimate limit.
            if output.iter().any(|v| v.abs() > 32.) {
                return Err("The model returned runaway stem levels.".into());
            }
            self.ready.reserve(output.len());
            for hop in output.as_chunks::<{ HOP * WIDTH }>().0 {
                let skip = self.skip.min(HOP);
                self.skip -= skip;
                for i in skip..HOP {
                    for channel in hop.as_chunks::<HOP>().0 {
                        self.ready.push(channel[i]);
                    }
                }
            }
        }
        self.pending.drain(..complete);
        Ok(())
    }

    pub fn ready(&self) -> &[f32] {
        &self.ready
    }

    pub fn consume(&mut self, frames: usize) {
        self.ready.drain(..frames * WIDTH);
    }
}
