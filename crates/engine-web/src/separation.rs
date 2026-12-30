//! Per-decoder tensor separation for player playback and WAV renders.
//! Never called from the audio callback.

use crate::{model, pipeline::Pipeline, tensor};
use audivane_dsp_core::stems::{MIX_RAMP_MS, Ramp, ms_frames};
use serde::Deserialize;
use std::{fs::File, io::Read, path::Path};

#[cfg(not(test))]
const MODELS: &str = "/data/stems-v1";
#[cfg(test)]
const MODELS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../../target/r48");

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Small,
    Medium,
    Quality,
}

impl Tier {
    fn bundle(self) -> (&'static str, &'static str) {
        match self {
            Tier::Small => ("small", "R48BZS"),
            Tier::Medium => ("medium", "R48BZ"),
            Tier::Quality => ("quality", "R48B"),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mix {
    pub tier: Tier,
    pub gains: [f32; 6],
}

impl Mix {
    pub fn validate(&self) -> Result<(), String> {
        if self.gains.iter().all(|v| (0.0..=4.0).contains(v)) {
            Ok(())
        } else {
            Err("Stem gains must be between 0 and 4.".into())
        }
    }
}

fn read_model(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    File::open(path)
        .and_then(|file| file.take(limit + 1).read_to_end(&mut bytes))
        .map_err(|e| format!("Could not read {}: {e}", path.display()))?;
    if bytes.len() as u64 > limit {
        return Err("Stems model is too large.".into());
    }
    Ok(bytes)
}

pub struct Separator {
    pipeline: Pipeline,
    source: Vec<f32>,
    stems: Vec<f32>,
    ramps: Option<[Ramp; 6]>,
}

impl Separator {
    pub fn new(tier: Tier, rate: u32) -> Result<Self, String> {
        Self::load(Path::new(MODELS), tier, rate)
    }

    fn load(root: &Path, tier: Tier, rate: u32) -> Result<Self, String> {
        if ![1, 2, 4, 8]
            .iter()
            .any(|n| rate == 44_100 * n || rate == 48_000 * n)
        {
            return Err("Unsupported sample rate for Stems.".into());
        }
        let (name, architecture) = tier.bundle();
        let dir = root.join(name);
        let json = read_model(&dir.join("model.json"), tensor::MAX_DIRECTORY)?;
        #[derive(Deserialize)]
        struct Header {
            architecture: String,
        }
        let header: Header = serde_json::from_slice(&json).map_err(|e| e.to_string())?;
        if header.architecture != architecture {
            return Err("Stems model does not match the requested tier.".into());
        }
        let weights = read_model(&dir.join("weights.bin"), tensor::MAX_PAYLOAD)?;
        let net = tensor::TensorEngine::load(&json, &weights)?;
        if net.stems() != 6 {
            return Err("Expected a six-stem model.".into());
        }
        Ok(Self {
            pipeline: Pipeline::new(model::Separator::new(net), rate),
            source: Vec::new(),
            stems: Vec::new(),
            ramps: None,
        })
    }

    pub fn push(
        &mut self,
        input: &[f32],
        gains: [f32; 6],
        isolated: Option<usize>,
        out: &mut Vec<f32>,
    ) -> Result<(), String> {
        if !input.len().is_multiple_of(2) {
            return Err("Incomplete stereo frame.".into());
        }
        self.stems.clear();
        self.pipeline.push(input, &mut self.stems)?;
        self.source.extend_from_slice(input);
        self.emit(gains, isolated, out)
    }

    pub fn finish(
        &mut self,
        gains: [f32; 6],
        isolated: Option<usize>,
        out: &mut Vec<f32>,
    ) -> Result<(), String> {
        self.stems.clear();
        self.pipeline.finish(&mut self.stems)?;
        self.emit(gains, isolated, out)?;
        self.ramps = None;
        if !self.source.is_empty() {
            return Err("Incomplete stem output.".into());
        }
        Ok(())
    }

    fn emit(
        &mut self,
        gains: [f32; 6],
        isolated: Option<usize>,
        out: &mut Vec<f32>,
    ) -> Result<(), String> {
        let count = self.stems.len() / 6;
        if count > self.source.len() || isolated.is_some_and(|i| i >= 6) {
            return Err("Invalid stem output.".into());
        }
        if count == 0 {
            return Ok(());
        }
        out.reserve(count);
        let frames = self.stems.as_chunks::<12>().0;
        if let Some(i) = isolated {
            for frame in frames {
                out.extend_from_slice(&frame[i * 2..i * 2 + 2]);
            }
        } else {
            // The initial mix applies immediately, including on short renders.
            let ramps = self
                .ramps
                .get_or_insert_with(|| gains.map(|g| Ramp::at(g.into())));
            let length = ms_frames(MIX_RAMP_MS, self.pipeline.rate().into());
            for (ramp, target) in ramps.iter_mut().zip(gains) {
                ramp.set(target.into(), length);
            }
            for (dry, frame) in self.source.as_chunks::<2>().0.iter().zip(frames) {
                let levels = ramps.each_mut().map(Ramp::step);
                out.extend(remix(dry, frame, levels));
            }
        }
        self.source.drain(..count);
        Ok(())
    }
}

// Keep the original source at unity. Scale the residual with the quietest
// stem so mute and solo never leak unassigned audio into the mix.
fn remix(dry: &[f32; 2], frame: &[f32; 12], gains: [f64; 6]) -> [f32; 2] {
    let base = gains.into_iter().fold(1.0, f64::min);
    let mut pair = [f64::from(dry[0]) * base, f64::from(dry[1]) * base];
    for (gain, stem) in gains.into_iter().zip(frame.as_chunks::<2>().0) {
        if gain != base {
            pair[0] += (gain - base) * f64::from(stem[0]);
            pair[1] += (gain - base) * f64::from(stem[1]);
        }
    }
    pair.map(|x| x as f32)
}

#[cfg(test)]
mod tests;
